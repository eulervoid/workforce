//! `wf fork`: a new workforce that starts where this one is, without what was lost.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, anyhow, bail};
use serde::Serialize;
use wf_core::event::{Event, EventBody, ForkAnnounced, ForkPoint, Genesis};
use wf_core::id::{EventId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey, MemberSeed, PrincipalKey, PrincipalSigner, Signed};
use wf_core::remedy::{Remedy, Step};
use wf_core::state::State;
use wf_daemon::{PeerOutcome, PeerSync, StorageHandle, listen_from_now};
use wf_net::Node;
use wf_store::{HistorySource, RedbStore, Replica};

use crate::cli::ForkArgs;
use crate::commands::emit;
use crate::devices::matching_devices;
use crate::network::{REFUSED_AS_REMOVED, network_for, sync_devices};
use crate::report::advised;
use crate::view::device_label;
use crate::workspace::{self, Replicated, WorkforceFile, Workspace};
use wf_daemon::DataDir;

/// The workforce the fork was made from, opened in this process, as the place its replica looks
/// for history before it asks a peer.
struct ParentReplica(Arc<Mutex<Box<Replica<RedbStore>>>>);

impl HistorySource for ParentReplica {
    fn history_behind(&self, parent: WorkforceId, wanted: &BTreeSet<EventId>) -> Vec<Event> {
        let replica = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        replica.history_behind(parent, wanted)
    }
}

/// The directory of a workforce that is being made, removed again unless it is completed.
pub(crate) struct Unfinished(Option<PathBuf>);

impl Unfinished {
    pub(crate) fn new(directory: PathBuf) -> Self {
        Self(Some(directory))
    }

    pub(crate) fn keep(&mut self) {
        self.0 = None;
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some(directory) = &self.0 {
            let _ = std::fs::remove_dir_all(directory);
        }
    }
}

/// What `--exclude` names.
#[derive(Debug, PartialEq, Eq)]
enum Exclusion {
    Device(DeviceKey),
    Member(PrincipalKey),
}

fn resolve_exclusion(state: &State, text: &str) -> anyhow::Result<Exclusion> {
    if let Some(handle) = text.strip_prefix('@') {
        let matches: Vec<PrincipalKey> = state
            .members()
            .filter(|(_, member)| member.handle.as_str() == handle)
            .map(|(principal, _)| *principal)
            .collect();
        return match matches.as_slice() {
            [principal] => Ok(Exclusion::Member(*principal)),
            [] => bail!("there is no member @{handle}"),
            several => {
                return Err(advised(
                    format!("@{handle} names {} members", several.len()),
                    Remedy::run("leave one out by its key, which this shows", "wf members"),
                ));
            }
        };
    }
    let wanted = text.to_lowercase();
    let by_key = wanted.len() >= wf_core::id::MIN_PREFIX_LEN;
    let devices = matching_devices(state, text)
        .into_iter()
        .map(Exclusion::Device);
    let members = state
        .members()
        .filter(|(principal, _)| by_key && principal.to_string().starts_with(&wanted))
        .map(|(principal, _)| Exclusion::Member(*principal));
    let mut matches: Vec<Exclusion> = devices.chain(members).collect();
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(advised(
            format!("there is no device or member `{text}`"),
            Remedy::new("see `wf device list` and `wf members`"),
        )),
        several => Err(advised(
            format!("`{text}` matches {several} devices or members"),
            Remedy::new("use more of its key"),
        )),
    }
}

/// What is left to do once the checkout names the fork.
const COMMIT_WORKFORCE_FILE: &str = "`.workforce.toml` now names the fork: commit it, unless you \
     keep it out of git, or other checkouts stay with the old workforce\n";

#[derive(Serialize)]
pub struct ForkView {
    pub workforce: String,
    pub parent: String,
    pub name: String,
    pub excluded_devices: Vec<String>,
    pub excluded_members: Vec<String>,
    pub members: Vec<String>,
    pub announced: bool,
    pub new_principal: bool,
    pub history_events: usize,
}

pub fn fork(
    json: bool,
    workspace: &mut Workspace,
    args: ForkArgs,
    cwd: &Path,
) -> anyhow::Result<()> {
    let state = workspace.state().clone();
    let parent = state
        .workforce_id()
        .context("the workforce has no genesis")?;
    let own_device = workspace.device_key();
    let own_principal = workspace.principal();
    let signer = workspace.principal_signer()?;

    let mut excluded_devices = BTreeSet::new();
    let mut excluded_members = BTreeSet::new();
    for text in &args.exclude {
        match resolve_exclusion(&state, text)? {
            Exclusion::Device(device) => excluded_devices.insert(device),
            Exclusion::Member(principal) => excluded_members.insert(principal),
        };
    }
    if excluded_members.contains(&own_principal) || excluded_devices.contains(&own_device) {
        bail!("a fork cannot leave out the device or member that makes it");
    }

    let founder_key = if args.new_principal {
        PrincipalSigner::generate(rand::random())
    } else {
        signer.clone()
    };
    let handle = state
        .member(&own_principal)
        .context("the founder is not a member")?
        .handle
        .clone();
    let seed_devices = |principal: &PrincipalKey| -> Vec<DeviceKey> {
        state
            .member(principal)
            .map(|member| {
                member
                    .devices
                    .iter()
                    .filter(|device| !excluded_devices.contains(device))
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    };
    // So that what they wrote with a key they replaced here is theirs in the fork too.
    let replaced_keys = |principal: &PrincipalKey| -> Vec<PrincipalKey> {
        (state.replaced_keys(*principal))
            .map(|(replaced, _)| replaced)
            .collect()
    };
    let founder = MemberSeed {
        principal: founder_key.key(),
        handle,
        devices: seed_devices(&own_principal),
        previous: (args.new_principal.then_some(own_principal).into_iter())
            .chain(replaced_keys(&own_principal))
            .collect(),
    };
    let members: Vec<MemberSeed> = state
        .members()
        .filter(|(principal, _)| {
            **principal != own_principal && !excluded_members.contains(principal)
        })
        .map(|(principal, member)| MemberSeed {
            principal: *principal,
            handle: member.handle.clone(),
            devices: seed_devices(principal),
            previous: replaced_keys(principal),
        })
        .collect();
    let kept: Vec<PrincipalKey> = std::iter::once(founder.principal)
        .chain(members.iter().map(|seed| seed.principal))
        .collect();
    let name = args
        .name
        .unwrap_or_else(|| format!("{} (fork)", state.name().unwrap_or_default()));
    let genesis = Genesis {
        name: name.clone(),
        founder,
        members,
        policy: state
            .policy()
            .context("the workforce has no policy")?
            .source
            .clone(),
        forked_from: Some(ForkPoint {
            workforce: parent,
            heads: state.heads().iter().copied().collect(),
        }),
    };
    let device = workspace
        .data
        .device()?
        .context("no device key on this machine")?;
    let genesis_event = state
        .fork_genesis_builder(
            own_device,
            Actor::Principal(founder_key.key()),
            wf_store::now_ms(),
        )
        .context("the workforce has no genesis")?
        .sign(
            &device,
            EventBody::Genesis(Signed::sign(&founder_key, None, genesis)?),
        )?;
    let child: WorkforceId = genesis_event.id().into();
    let mut unfinished = Unfinished::new(workspace.data.workforce(&child));
    workspace.data.store_principal(&child, &founder_key)?;

    let history_events = state.event_count();
    // Before the fork exists, so that a daemon that loads it finds the repository made.
    make_repository(&workspace.data, parent, child, &state, cwd)?;
    workspace.create_fork(genesis_event)?;

    let announce = !args.new_principal && state.is_owner(&own_principal);
    if announce {
        workspace.author(EventBody::ForkAnnounced(Signed::sign(
            &signer,
            Some(parent),
            ForkAnnounced {
                to: child,
                members: kept.clone(),
            },
        )?))?;
    }
    let file = toml::to_string(&WorkforceFile { id: child })?;
    std::fs::write(find_file(cwd)?, file)?;
    unfinished.keep();

    let describe = |device: &DeviceKey| device_label(&state, *device);
    emit(
        json,
        &ForkView {
            workforce: child.to_string(),
            parent: parent.to_string(),
            name,
            excluded_devices: excluded_devices.iter().map(describe).collect(),
            excluded_members: excluded_members
                .iter()
                .map(|principal| state.actor_label(&Actor::Principal(*principal)))
                .collect(),
            members: kept
                .iter()
                .map(|principal| {
                    state.actor_label(&Actor::Principal(
                        if args.new_principal && *principal == founder_key.key() {
                            own_principal
                        } else {
                            *principal
                        },
                    ))
                })
                .collect(),
            announced: announce,
            new_principal: args.new_principal,
            history_events,
        },
        |view| {
            let mut out = format!(
                "forked \"{}\" ({}) from {} with {} events of history\n",
                view.name, view.workforce, view.parent, view.history_events
            );
            for device in &view.excluded_devices {
                out.push_str(&format!("left out device {device}\n"));
            }
            for member in &view.excluded_members {
                out.push_str(&format!("left out member {member}\n"));
            }
            if view.new_principal {
                out.push_str(
                    "founded with a new principal key; the old workforce keeps the old one\n",
                );
            }
            out.push_str(&format!(
                "this directory now uses the fork; on each other device run `wf fork accept {}`\n",
                view.workforce
            ));
            out.push_str(COMMIT_WORKFORCE_FILE);
            if !view.announced {
                out.push_str("the fork is not announced in the old workforce\n");
            }
            out
        },
    )
}

fn find_file(cwd: &Path) -> anyhow::Result<std::path::PathBuf> {
    Ok(workspace::require_workforce(cwd)?.0)
}

#[derive(Serialize)]
pub struct AcceptView {
    pub workforce: String,
    pub events: usize,
}

pub fn accept(
    json: bool,
    data: DataDir,
    cwd: &Path,
    id: &str,
    relay: Option<&str>,
) -> anyhow::Result<()> {
    let child: WorkforceId = id
        .parse()
        .map_err(|_| anyhow!("`{id}` is not a workforce id"))?;
    let network = network_for(relay)?;
    let workspace = Workspace::open(data.clone(), cwd, false)?;
    let announced = workspace
        .state()
        .announcements()
        .find(|announcement| announcement.to == child);
    match announced {
        Some(announcement) if !announcement.members.contains(&workspace.principal()) => bail!(
            "{} left you out of the fork {child}, so you cannot follow it",
            workspace
                .state()
                .actor_label(&Actor::Principal(announcement.by))
        ),
        Some(_) => {}
        None => eprintln!("note: this workforce has no announcement of a fork to {child}"),
    }
    let own = workspace.device_key();
    let bootstrap = bootstrap_devices(workspace.state(), child, own);
    let parent = workspace
        .state()
        .workforce_id()
        .context("the workforce has no genesis")?;
    let repository = wf_vcs::bare_repository(&data.workforce(&child));
    let mut unfinished = Unfinished::new(repository.clone());
    if repository.join("HEAD").is_file() {
        unfinished.keep();
    }
    // Before the fork is followed, so that a daemon that loads it finds the repository made.
    make_repository(&data, parent, child, workspace.state(), cwd)?;
    let (replicated, _) = workspace.into_replicated();

    // Whoever keeps the log of this machine (the daemon, or this process) takes the fork in. The
    // history comes from the workforce it was forked from when this machine has it.
    let events = match replicated {
        Replicated::Daemon(mut client) => {
            let results = client.follow(child, bootstrap)?;
            require_an_answer(&results)?;
            let state = client.state(child)?;
            check_member(&state, own, child)?;
            state.event_count()
        }
        Replicated::Local(parent, device) => {
            let store = workspace::store_path(&data, &child)?;
            let parent = Arc::new(Mutex::new(parent));
            let history = move || Some(Box::new(ParentReplica(Arc::clone(&parent))) as Box<_>);
            let storage = StorageHandle::open(store, child, listen_from_now(), history, |_| {})?;
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let node: Arc<Node<_>> = Arc::new(Node::start(&device, network).await?);
                node.serve(child, storage.clone());
                let results = sync_devices(&node, child, bootstrap).await;
                require_an_answer(&results)
            })?;
            let state = storage.with_blocking(|replica| replica.state().clone())?;
            check_member(&state, own, child)?;
            state.event_count()
        }
    };
    let file = toml::to_string(&WorkforceFile { id: child })?;
    std::fs::write(workspace::require_workforce(cwd)?.0, file)?;
    unfinished.keep();
    emit(
        json,
        &AcceptView {
            workforce: child.to_string(),
            events,
        },
        |view| {
            format!(
                "following workforce {} ({} events)\n{COMMIT_WORKFORCE_FILE}",
                view.workforce, view.events
            )
        },
    )
}

/// Makes the repository of the fork `child` from that of `parent`, with the target `parent`
/// has, and makes it the remote `wf` of the checkout at `cwd`, if there is one.
fn make_repository(
    data: &DataDir,
    parent: WorkforceId,
    child: WorkforceId,
    state: &State,
    cwd: &Path,
) -> anyhow::Result<()> {
    let merge = &state
        .policy()
        .context("the workforce has no policy")?
        .policy
        .merge;
    let checkout = match wf_vcs::GitCli::checkout_root(cwd) {
        Ok(root) => Some(root),
        Err(wf_vcs::VcsError::NotARepository(_)) => None,
        Err(error) => return Err(error.into()),
    };
    wf_vcs::GitCli::create_fork_repository(
        &wf_vcs::bare_repository(&data.workforce(&child)),
        merge.target.as_str(),
        &wf_vcs::bare_repository(&data.workforce(&parent)),
        checkout.as_deref(),
        wf_vcs::Upstream::from(&merge.mode),
    )?;
    Ok(())
}

/// Where to look for a fork: the devices of the members the announcement says it keeps, so a
/// device that was left out is not asked. Without an announcement, every other device.
fn bootstrap_devices(state: &State, child: WorkforceId, own: DeviceKey) -> Vec<DeviceKey> {
    let kept = state
        .announcements()
        .find(|announcement| announcement.to == child)
        .map(|announcement| &announcement.members);
    state
        .devices()
        .filter(|info| info.removed.is_none())
        .filter(|info| kept.is_none_or(|members| members.contains(&info.principal)))
        .map(|info| info.device)
        .filter(|device| *device != own)
        .collect()
}

/// Fails with what each device came to when none of them answered.
fn require_an_answer(results: &[PeerSync]) -> anyhow::Result<()> {
    let failures: Vec<String> = results
        .iter()
        .filter_map(|result| match &result.outcome {
            PeerOutcome::Synced { .. } => None,
            PeerOutcome::NoAnswer(reason) => Some(format!("{}: {reason}", result.label)),
            PeerOutcome::Removed(_) => Some(format!("{} {REFUSED_AS_REMOVED}", result.label)),
        })
        .collect();
    if failures.len() == results.len() {
        bail!(
            "no device that has the fork answered:\n  {}",
            failures.join("\n  ")
        );
    }
    Ok(())
}

fn check_member(state: &State, device: DeviceKey, child: WorkforceId) -> anyhow::Result<()> {
    if state.workforce_id() != Some(child) {
        return Err(advised(
            "the devices that answered do not have the fork yet",
            Remedy::new("try again later"),
        ));
    }
    if state.principal_of(&device).is_none() {
        bail!("this device is not part of the fork");
    }
    if state.history_incomplete() {
        return Err(advised(
            "the history of the fork is still arriving",
            Remedy::in_order(
                "follow it",
                [
                    Step::run("fetch the rest", "wf sync"),
                    Step::run("accept it again", format!("wf fork accept {child}")),
                ],
            ),
        ));
    }
    Ok(())
}

#[derive(Serialize)]
pub struct ForkListView {
    pub workforce: String,
    pub parent: Option<ParentView>,
    pub forks: Vec<ForkedView>,
}

#[derive(Serialize)]
pub struct ParentView {
    pub workforce: String,
    pub heads: usize,
}

#[derive(Serialize)]
pub struct ForkedView {
    pub workforce: String,
    pub announced_by: String,
    pub members: Vec<String>,
}

pub fn list(json: bool, workspace: &Workspace) -> anyhow::Result<()> {
    let state = workspace.state();
    let view = ForkListView {
        workforce: state
            .workforce_id()
            .map(|id| id.to_string())
            .unwrap_or_default(),
        parent: state.fork_point().map(|(parent, heads)| ParentView {
            workforce: parent.to_string(),
            heads: heads.len(),
        }),
        forks: state
            .announcements()
            .map(|announcement| ForkedView {
                workforce: announcement.to.to_string(),
                announced_by: state.actor_label(&Actor::Principal(announcement.by)),
                members: announcement
                    .members
                    .iter()
                    .map(|principal| state.actor_label(&Actor::Principal(*principal)))
                    .collect(),
            })
            .collect(),
    };
    emit(json, &view, |view| {
        let mut out = String::new();
        match &view.parent {
            Some(parent) => out.push_str(&format!(
                "forked from {} at {} heads\n",
                parent.workforce, parent.heads
            )),
            None => out.push_str("not a fork\n"),
        }
        if view.forks.is_empty() {
            out.push_str("no forks announced\n");
        }
        for fork in &view.forks {
            out.push_str(&format!(
                "fork {} announced by {}, keeping {}\n",
                fork.workforce,
                fork.announced_by,
                fork.members.join(", ")
            ));
        }
        out
    })
}

#[cfg(test)]
mod tests {
    use wf_core::identity::{DeviceSigner, PrincipalSigner};
    use wf_core::state::Trust;
    use wf_core::testing::Fixture;

    use super::*;
    use crate::devices::member_views;

    /// A state in which a leaked member invite for `@bob` was redeemed by two principals.
    fn two_bobs() -> (State, PrincipalKey, PrincipalKey) {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let (invite, secret) = fixture.member_invite(&state, "bob", 2_000, 10_000);
        state.receive(invite.clone(), Trust::Untrusted).unwrap();
        let (bob, other) = (
            PrincipalSigner::from_bytes(&[30; 32]).unwrap(),
            PrincipalSigner::from_bytes(&[40; 32]).unwrap(),
        );
        let joins = [
            (DeviceSigner::from_bytes(&[31; 32]).unwrap(), &bob),
            (DeviceSigner::from_bytes(&[41; 32]).unwrap(), &other),
        ]
        .map(|(device, principal)| {
            fixture.join_member(&state, &device, principal, &invite, &secret, 2_001)
        });
        for join in joins {
            state.receive(join, Trust::Untrusted).unwrap();
        }
        (state, bob.key(), other.key())
    }

    #[test]
    fn two_members_with_one_handle_are_flagged_and_one_is_left_out_by_its_key() {
        let (state, bob, other) = two_bobs();
        let views = member_views(&state);
        let flagged: Vec<&str> = views
            .iter()
            .filter(|view| !view.flags.is_empty())
            .map(|view| view.principal.as_str())
            .collect();
        assert_eq!(flagged.len(), 2, "both bobs, not the founder");
        for principal in [bob, other] {
            assert!(flagged.contains(&principal.to_string().as_str()));
        }
        let flag = &views
            .iter()
            .find(|view| view.principal == other.to_string())
            .unwrap()
            .flags[0];
        assert!(
            flag.contains(&format!("wf members remove {}", other.fmt_short())),
            "{flag}"
        );

        let error = resolve_exclusion(&state, "@bob").unwrap_err().to_string();
        assert!(error.contains("@bob names 2 members"), "{error}");
        assert_eq!(
            resolve_exclusion(&state, &other.fmt_short()).unwrap(),
            Exclusion::Member(other)
        );
    }
}
