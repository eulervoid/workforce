//! Commands that talk to other devices.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::event::{DeviceProfile, Event, EventBody, InviteCreated, InviteKind, MemberAccepted};
use wf_core::id::{HashId, WorkforceId};
use wf_core::identity::{
    Actor, DeviceKey, DeviceSigner, InviteSigner, PrincipalKey, PrincipalSigner, Signed,
};
use wf_core::invite::InviteCode;
use wf_core::name::{AgentName, Handle, Requirement};
use wf_core::remedy::{Advised, Remedy};
use wf_core::state::State;
use wf_daemon::client::DaemonClient;
use wf_daemon::{
    PeerOutcome, PeerSync, RemovalNotice, StorageHandle, listen_from_now, peers_of, sync_all,
};
use wf_net::{NetError, Network, Node, Route};
use wf_store::Replica;

use crate::cli::{InviteDeviceArgs, InviteMemberArgs, JoinArgs, SyncArgs};
use crate::commands::emit;
use crate::interactive::Mode;
use crate::report::advised;
use crate::view::{device_label, timestamp_now};
use crate::workspace::{self, Replicated, WORKFORCE_FILE, WorkforceFile, Workspace};
use wf_daemon::DataDir;

pub(crate) async fn sync_devices(
    node: &Arc<Node<StorageHandle>>,
    workforce: WorkforceId,
    devices: Vec<DeviceKey>,
) -> Vec<PeerSync> {
    let peers = devices
        .into_iter()
        .map(|device| (device, device.fmt_short()))
        .collect();
    sync_all(node, workforce, peers).await
}

#[derive(Serialize)]
pub struct PeerView {
    pub device: String,
    pub reached: bool,
    pub sent: usize,
    pub received: usize,
    pub rejected: usize,
    /// How the device was reached: absent when it was not, or when the connection had not settled
    /// on a route.
    pub route: Option<Route>,
    pub error: Option<String>,
}

impl From<&PeerSync> for PeerView {
    fn from(peer: &PeerSync) -> Self {
        match &peer.outcome {
            PeerOutcome::Synced {
                sent,
                received,
                rejected,
                route,
            } => Self {
                device: peer.label.clone(),
                reached: true,
                sent: *sent,
                received: *received,
                rejected: *rejected,
                route: *route,
                error: None,
            },
            PeerOutcome::NoAnswer(error) => Self::not_synced(peer, error.clone()),
            PeerOutcome::Removed(_) => Self::not_synced(peer, REFUSED_AS_REMOVED.to_string()),
        }
    }
}

impl PeerView {
    fn not_synced(peer: &PeerSync, error: String) -> Self {
        Self {
            device: peer.label.clone(),
            reached: false,
            sent: 0,
            received: 0,
            rejected: 0,
            route: None,
            error: Some(error),
        }
    }
}

/// What a device came to that refused this machine.
pub(crate) const REFUSED_AS_REMOVED: &str =
    "refuses this machine, which was removed from the workforce";

#[derive(Serialize)]
pub struct SyncView {
    pub device: String,
    pub peers: Vec<PeerView>,
    pub events: usize,
    pub serving: bool,
}

fn render(view: &SyncView) -> String {
    let mut out = String::new();
    if view.peers.is_empty() {
        out.push_str("no other devices to sync with\n");
    }
    for peer in &view.peers {
        match &peer.error {
            None => out.push_str(&format!(
                "{}{}: sent {}, received {} events{}\n",
                peer.device,
                match peer.route {
                    Some(Route::Direct) => " (direct)",
                    Some(Route::Relayed) => " (relayed)",
                    None => "",
                },
                peer.sent,
                peer.received,
                if peer.rejected > 0 {
                    format!(" ({} rejected)", peer.rejected)
                } else {
                    String::new()
                }
            )),
            Some(error) => out.push_str(&format!("{}: {error}\n", peer.device)),
        }
    }
    out.push_str(&format!("{} events known\n", view.events));
    out
}

pub fn network_for(relay: Option<&str>) -> anyhow::Result<Network> {
    match relay {
        None => Ok(Network::Internet),
        Some(url) => Ok(Network::InternetWithRelay(
            url.parse()
                .with_context(|| format!("`{url}` is not a relay url"))?,
        )),
    }
}

/// The log of a command that syncs, and may write to it in between. The daemon keeps it and talks to
/// the other devices, or without one this process does both.
pub(crate) enum OnlineLog {
    Daemon {
        client: Box<DaemonClient>,
        workforce: WorkforceId,
    },
    Local(Box<LocalLog>),
}

pub(crate) struct LocalLog {
    workforce: WorkforceId,
    signer: DeviceSigner,
    actor: Actor,
    storage: StorageHandle,
    removal_notice: RemovalNotice,
    node: Arc<Node<StorageHandle>>,
    runtime: tokio::runtime::Runtime,
}

impl OnlineLog {
    /// Takes over the log of `workspace`; `network` is for a machine without a daemon.
    pub(crate) fn open(workspace: Workspace, network: Network) -> anyhow::Result<Self> {
        let store = workspace::store_path(&workspace.data, &workspace.workforce())?;
        let actor = workspace.actor().clone();
        let notice = workspace.data.removal_notice(&workspace.workforce());
        let (replicated, workforce) = workspace.into_replicated();
        let (replica, signer) = match replicated {
            Replicated::Daemon(client) => return Ok(Self::Daemon { client, workforce }),
            Replicated::Local(replica, signer) => (replica, *signer),
        };
        // The storage task opens the store again, which only one replica can hold at a time.
        drop(replica);
        let storage = StorageHandle::open(store, workforce, listen_from_now(), || None, |_| {})?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let node = runtime.block_on(async {
            let node = Node::start(&signer, network)
                .await
                .context("starting the network endpoint")?;
            node.serve(workforce, storage.clone());
            anyhow::Ok(Arc::new(node))
        })?;
        Ok(Self::Local(Box::new(LocalLog {
            workforce,
            signer,
            actor,
            storage,
            removal_notice: RemovalNotice::at(notice),
            node,
            runtime,
        })))
    }

    pub(crate) fn state(&mut self) -> anyhow::Result<State> {
        match self {
            Self::Daemon { client, workforce } => Ok(client.state(*workforce)?),
            Self::Local(local) => Ok(local
                .storage
                .with_blocking(|replica| replica.state().clone())?),
        }
    }

    /// Syncs with every other device of the workforce.
    pub(crate) fn sync(&mut self) -> anyhow::Result<Vec<PeerSync>> {
        match self {
            Self::Daemon { client, workforce } => Ok(client.sync_now(*workforce)?),
            Self::Local(local) => {
                let own = local.signer.key();
                let peers = local.storage.with_blocking(move |replica| {
                    let state = replica.state();
                    peers_of(state, own)
                        .into_iter()
                        .map(|peer| (peer, device_label(state, peer)))
                        .collect()
                })?;
                Ok(local.sync_with(peers))
            }
        }
    }

    /// Writes `body` to the log and tells those of `devices` that are still in the workforce. A
    /// daemon tells them by itself. Returns the event, and what came of telling each device.
    pub(crate) fn author(
        &mut self,
        body: EventBody,
        devices: Vec<(DeviceKey, String)>,
    ) -> anyhow::Result<(Event, Vec<PeerSync>)> {
        match self {
            Self::Daemon { client, workforce } => {
                Ok((client.author(*workforce, body)?, Vec::new()))
            }
            Self::Local(local) => {
                let (signer, actor) = (local.signer.clone(), local.actor.clone());
                let event = local.storage.with_blocking(move |replica| {
                    replica.author(&signer, actor, wf_store::now_ms(), body)
                })??;
                Ok((event, local.sync_with(devices)))
            }
        }
    }
}

impl LocalLog {
    fn sync_with(&self, peers: Vec<(DeviceKey, String)>) -> Vec<PeerSync> {
        self.runtime.block_on(async {
            let results = sync_all(&self.node, self.workforce, peers).await;
            self.removal_notice
                .hear(&self.storage, self.signer.key(), &results)
                .await;
            results
        })
    }
}

pub fn sync(json: bool, workspace: Workspace, args: SyncArgs) -> anyhow::Result<()> {
    let network = network_for(args.relay.as_deref())?;
    if args.serve && workspace.follows_daemon() {
        return Err(advised(
            "the daemon of this machine is already serving",
            Remedy::new("leave out --serve"),
        ));
    }
    let own = workspace.device_key();
    let mut log = OnlineLog::open(workspace, network)?;
    if args.serve {
        eprintln!(
            "serving as device {} since {}; interrupt to stop",
            own,
            timestamp_now()
        );
    }
    let results = log.sync()?;
    let events = log.state()?.event_count();
    finish(json, own, &results, events, args.serve)?;
    if args.serve
        && let OnlineLog::Local(local) = &log
    {
        local.runtime.block_on(tokio::signal::ctrl_c())?;
    }
    Ok(())
}

fn finish(
    json: bool,
    device: DeviceKey,
    peers: &[PeerSync],
    events: usize,
    serving: bool,
) -> anyhow::Result<()> {
    let view = SyncView {
        device: device.to_string(),
        peers: peers.iter().map(PeerView::from).collect(),
        events,
        serving,
    };
    emit(json, &view, render)?;
    if !serving && !peers.is_empty() && peers.iter().all(|peer| !peer.reached()) {
        bail!("could not sync with any other device");
    }
    Ok(())
}

#[derive(Serialize)]
pub struct InviteView {
    pub code: String,
    pub expires: String,
}

pub fn invite_device(
    json: bool,
    workspace: &mut Workspace,
    args: InviteDeviceArgs,
) -> anyhow::Result<()> {
    invite(json, workspace, InviteKind::Device, args.expires)
}

pub fn invite_member(
    json: bool,
    workspace: &mut Workspace,
    args: InviteMemberArgs,
) -> anyhow::Result<()> {
    let handle = Handle::new(args.handle.strip_prefix('@').unwrap_or(&args.handle))?;
    invite(json, workspace, InviteKind::Member { handle }, args.expires)
}

/// Writes an invite of `kind` that works for `expires`, and prints its code.
fn invite(
    json: bool,
    workspace: &mut Workspace,
    kind: InviteKind,
    expires: humantime::Duration,
) -> anyhow::Result<()> {
    let signer = workspace.principal_signer()?;
    let new = NewInvite::sign(workspace.workforce(), &signer, kind, expires)?;
    let event = workspace.author(new.body.clone())?;
    let view = new.view(workspace.state(), workspace.device_key(), &event);
    emit(json, &view, |view| render_invite(view, &new.kind))
}

/// An invite that is not written yet, with what makes its code.
pub(crate) struct NewInvite {
    pub(crate) body: EventBody,
    kind: InviteKind,
    secret: InviteSigner,
    signer: PrincipalKey,
    expires_ms: u64,
}

impl NewInvite {
    /// Signs an invite of `kind` that works for `expires` from now on.
    pub(crate) fn sign(
        workforce: WorkforceId,
        signer: &PrincipalSigner,
        kind: InviteKind,
        expires: humantime::Duration,
    ) -> anyhow::Result<Self> {
        let lifetime = u64::try_from(Duration::from(expires).as_millis()).unwrap_or(u64::MAX);
        let expires_ms = wf_store::now_ms().saturating_add(lifetime);
        let secret = InviteSigner::generate(rand::random());
        let statement = InviteCreated {
            kind: kind.clone(),
            invite: secret.key(),
            expires_ms,
        };
        Ok(Self {
            body: EventBody::InviteCreated(Signed::sign(signer, Some(workforce), statement)?),
            kind,
            secret,
            signer: signer.key(),
            expires_ms,
        })
    }

    /// The code, once `event` carries the invite. It names `device`, this one, and the other
    /// devices of its principal to join through.
    pub(crate) fn view(&self, state: &State, device: DeviceKey, event: &Event) -> InviteView {
        let mut bootstrap = vec![device];
        bootstrap.extend(
            peers_of(state, device)
                .into_iter()
                .filter(|peer| state.principal_of(peer) == Some(self.signer)),
        );
        let workforce = event.content.workforce.expect("an invite is no genesis");
        let code = InviteCode::new(workforce, event.id(), &self.secret, bootstrap);
        let expires = i64::try_from(self.expires_ms)
            .ok()
            .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
            .map_or_else(|| "unknown".to_string(), |time| time.to_string());
        InviteView {
            code: code.to_string(),
            expires,
        }
    }
}

pub(crate) fn render_invite(view: &InviteView, kind: &InviteKind) -> String {
    let (joiner, then) = match kind {
        InviteKind::Device => ("on the new machine".to_string(), String::new()),
        InviteKind::Member { handle } => (
            format!("on @{handle}'s machine"),
            format!(
                "@{handle} will be able to read all code, every transcript and work not committed yet\n"
            ),
        ),
        InviteKind::Replacement { .. } => (
            "on a machine of theirs".to_string(),
            "it may be one they had, unless its device key was stolen too; for each of the others they run `wf invite device` there\n"
                .to_string(),
        ),
    };
    format!(
        "{}\nvalid until {}; {joiner}, inside a clone of this repository, run:\n  wf join <code> --name <machine>\nthis machine must be online: run `wf daemon start` or `wf sync --serve`\n{then}",
        view.code, view.expires
    )
}

#[derive(Serialize)]
pub struct JoinView {
    pub workforce: String,
    pub device: String,
    pub name: String,
    pub principal: String,
    pub events: usize,
    /// wf's repository of the workforce on this machine, which a checkout takes the remote `wf`
    /// from.
    pub repository: String,
    /// Where the principal key of the new member is, when a member invite made this machine's
    /// principal a new member.
    pub principal_key: Option<String>,
    /// Whether the new key goes on for one that was removed, rather than for a new member.
    pub replaces_key: bool,
    /// What this machine says of itself since an earlier run of the join, when this run asked for
    /// something else, which was not used.
    pub kept_profile: Option<DeviceProfile>,
    /// The branch that work is merged into.
    pub target: String,
    /// Whether `repository` has the target already, so that a checkout can fetch it.
    pub has_target: bool,
    /// The key that git lacks for agents to commit here, such as `user.email`.
    pub missing_git_config: Option<String>,
}

/// The operating system and architecture of this machine, as requirements items can name.
pub(crate) fn detect_hardware() -> String {
    format!(
        "os:{}, arch:{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    )
}

/// Hardware as given on the command line, checked and written the way profiles keep it, with the
/// detected `os:` and `arch:` unless it names others.
pub(crate) fn hardware(text: &str) -> anyhow::Result<String> {
    let given = DeviceProfile::parse_hardware(text)
        .with_context(|| format!("`{text}` is not a list of requirements such as `gpu`"))?;
    let names_another = |detected: &Requirement| {
        let kind = detected.as_str().split_once(':').map(|(kind, _)| kind);
        given
            .iter()
            .any(|requirement| requirement.as_str().split_once(':').map(|(kind, _)| kind) == kind)
    };
    let detected = DeviceProfile::parse_hardware(&detect_hardware())
        .context("the os and arch of this machine")?;
    Ok(detected
        .iter()
        .filter(|detected| !names_another(detected))
        .chain(&given)
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", "))
}

pub(crate) fn parse_agents(agents: &[String]) -> anyhow::Result<BTreeMap<AgentName, u32>> {
    agents
        .iter()
        .map(|text| {
            let (name, sessions) = text
                .split_once('=')
                .with_context(|| format!("`{text}` is not NAME=SESSIONS"))?;
            Ok((
                AgentName::new(name)?,
                sessions
                    .parse()
                    .with_context(|| format!("`{sessions}` is not a number"))?,
            ))
        })
        .collect()
}

fn ask_device_name() -> anyhow::Result<String> {
    use std::io::{BufRead, Write};
    eprint!("name for this machine: ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub fn join(
    json: bool,
    mode: Mode,
    args: JoinArgs,
    data: DataDir,
    cwd: &Path,
) -> anyhow::Result<()> {
    let code: InviteCode = args.code.parse().context("reading the invite code")?;
    let name = match args.name {
        Some(name) => name,
        None if mode == Mode::Interactive => ask_device_name()?,
        None => bail!("pass --name to say what this machine is called"),
    };
    if name.trim().is_empty() {
        bail!("the device name must not be empty");
    }
    let profile = DeviceProfile {
        name,
        hardware: match args.hardware {
            Some(text) => hardware(&text)?,
            None => detect_hardware(),
        },
        agents: parse_agents(&args.agents)?,
        max_sessions: args.max_sessions,
    };
    let network = network_for(args.relay.as_deref())?;

    let has_workforce_file = match workspace::find_workforce(cwd)? {
        Some((_, id)) if id != code.workforce => bail!(
            "this directory belongs to workforce {}, but the invite is for {}",
            id.short(),
            code.workforce.short()
        ),
        Some(_) => true,
        None => false,
    };
    let joined = join_with(&code, profile.clone(), network, &data)?;
    // Only now, so that a join that failed leaves the directory free for another invite.
    if !has_workforce_file {
        let path = cwd.join(WORKFORCE_FILE);
        let file = toml::to_string(&WorkforceFile { id: code.workforce })?;
        std::fs::write(&path, file).with_context(|| {
            Advised::new(
                format!(
                    "this machine joined, but {} could not be written",
                    path.display()
                ),
                Remedy::new("run the same `wf join` again"),
            )
        })?;
    }
    finish_join(json, &joined, &code, &profile, &data)
}

/// What a join leaves on this machine.
struct Joined {
    state: State,
    device: DeviceKey,
    /// The key [`member_key`] gave, which a device invite has no use for.
    member_key: PrincipalSigner,
}

/// Redeems `code` for the device of this machine.
fn join_with(
    code: &InviteCode,
    profile: DeviceProfile,
    network: Network,
    data: &DataDir,
) -> anyhow::Result<Joined> {
    // A daemon on this machine owns the device key, the stores and the endpoint: it joins.
    if let Some(mut client) = data.connect_daemon()? {
        let device = client.device();
        // A daemon that does not serve the workforce yet answers with an error.
        let before = match client.state(code.workforce) {
            Ok(state) => binding_before(data, &state, device, code)?,
            Err(_) => BindingBefore::None,
        };
        let member_key = member_key(data, code, before)?;
        client.join(
            code.workforce,
            code,
            profile,
            accept(&member_key, code, device)?,
        )?;
        let state = client.state(code.workforce)?;
        return Ok(Joined {
            state,
            device,
            member_key,
        });
    }

    let device = data.device_or_create()?;
    let store = workspace::store_path(data, &code.workforce)?;
    let replica = Replica::open_at(&store, code.workforce)?;
    let before = binding_before(data, replica.state(), device.key(), code)?;
    drop(replica);
    let member_key = member_key(data, code, before)?;
    let accepted = accept(&member_key, code, device.key())?;
    let storage = StorageHandle::open(store, code.workforce, listen_from_now(), || None, |_| {})?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let state = runtime.block_on(async {
        let node = Node::start(&device, network)
            .await
            .context("starting the network endpoint")?;
        let mut failures = Vec::new();
        let mut joined = false;
        for bootstrap in &code.bootstrap {
            let signer = device.clone();
            let invite = code.invite;
            let proof = code.prove(device.key())?;
            let (accepted, profile) = (accepted.clone(), profile.clone());
            let author = {
                let storage = storage.clone();
                move || async move {
                    storage
                        .with(move |replica| {
                            replica.bind_device(
                                &signer,
                                invite,
                                proof,
                                accepted,
                                profile,
                                wf_store::now_ms(),
                            )
                        })
                        .await?
                        .map_err(Into::into)
                }
            };
            let result = match wf_net::endpoint_id(*bootstrap) {
                Ok(peer) => node.join(code, peer, &storage, author).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => {
                    joined = true;
                    // The daemon fetches what this could not once it runs, so the join stands.
                    if let Err(error) = build_repository(&node, &storage, data, *bootstrap).await {
                        eprintln!(
                            "could not fetch the project from {}: {error:#}",
                            bootstrap.fmt_short()
                        );
                    }
                    break;
                }
                Err(error @ (NetError::JoinRefused { .. } | NetError::JoinAuthoring(_))) => {
                    node.shutdown().await;
                    return Err(error.into());
                }
                Err(error) => failures.push(wf_daemon::explain(&error)),
            }
        }
        node.shutdown().await;
        if !joined {
            bail!(
                "could not join through any device of the invite:\n  {}",
                failures.join("\n  ")
            );
        }
        anyhow::Ok(storage.with(|replica| replica.state().clone()).await?)
    })?;
    Ok(Joined {
        state,
        device: device.key(),
        member_key,
    })
}

/// Makes wf's repository of the workforce in `storage`, just joined through `device`, with the
/// branches `device` has.
async fn build_repository(
    node: &Node<StorageHandle>,
    storage: &StorageHandle,
    data: &DataDir,
    device: DeviceKey,
) -> anyhow::Result<()> {
    let state = storage.with(|replica| replica.state().clone()).await?;
    let workforce = state
        .workforce_id()
        .context("the join brought no workforce")?;
    let merge = &state
        .policy()
        .context("the workforce has no policy")?
        .policy
        .merge;
    let binary = std::env::current_exe().context("finding the wf binary")?;
    let directory = data.workforce(&workforce);
    wf_daemon::build_joined_repository(node, &binary, &directory, workforce, merge, device).await?;
    Ok(())
}

/// Whether this machine was in the workforce when it joins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BindingBefore {
    /// It was not, or only by this invite: a join with it that stopped halfway may run again.
    None,
    /// It was, and was removed, so that it may join again.
    Removed,
}

/// Fails for a device that is bound already, other than by this invite, and was not removed as far
/// as this machine knows.
fn binding_before(
    data: &DataDir,
    state: &State,
    device: DeviceKey,
    code: &InviteCode,
) -> anyhow::Result<BindingBefore> {
    let notice = RemovalNotice::at(data.removal_notice(&code.workforce));
    if notice.removed_by(state, device).is_some() {
        return Ok(BindingBefore::Removed);
    }
    let redeemed_here = state
        .invite(&code.invite)
        .is_some_and(|invite| invite.redeemed_by.contains(&device));
    if state.principal_of(&device).is_some() && !redeemed_here {
        return Err(advised(
            "this machine has already joined the workforce",
            Remedy::run(
                "if it was removed, let it learn so from another machine and join again",
                "wf sync",
            ),
        ));
    }
    Ok(BindingBefore::None)
}

/// The principal key of the new member, in case the invite is a member invite, which the join
/// learns only from the log it receives: the one an earlier run of this join kept, or a new one.
/// It is kept at `<wf>/principal.key` before the join writes `MemberJoined`, so a member is never
/// without their key; a device invite has a new one removed again. On a machine that was in the
/// workforce before, the key it has is of who it was then: a new one waits beside it.
fn member_key(
    data: &DataDir,
    code: &InviteCode,
    before: BindingBefore,
) -> anyhow::Result<PrincipalSigner> {
    if let Some(joining) = data.joining_principal(&code.workforce)? {
        return Ok(joining);
    }
    if before == BindingBefore::Removed {
        let principal = PrincipalSigner::generate(rand::random());
        data.store_joining_principal(&code.workforce, &principal)?;
        return Ok(principal);
    }
    if let Some(kept) = data.principal(&code.workforce)? {
        return Ok(kept);
    }
    let principal = PrincipalSigner::generate(rand::random());
    data.store_principal(&code.workforce, &principal)?;
    Ok(principal)
}

/// What the new member signs, as the CLI signs the genesis at `wf init`: that they accept the
/// invite for this device.
fn accept(
    principal: &PrincipalSigner,
    code: &InviteCode,
    device: DeviceKey,
) -> anyhow::Result<Signed<MemberAccepted>> {
    Ok(Signed::sign(
        principal,
        Some(code.workforce),
        MemberAccepted {
            invite: code.invite,
            device,
        },
    )?)
}

fn finish_join(
    json: bool,
    joined: &Joined,
    code: &InviteCode,
    asked: &DeviceProfile,
    data: &DataDir,
) -> anyhow::Result<()> {
    let Joined {
        state,
        device,
        member_key,
    } = joined;
    let principal = state
        .principal_of(device)
        .context("the join did not bind this device")?;
    let profile = state
        .device_profile(*device)
        .context("the join wrote no profile of this device")?;
    let policy = &state
        .policy()
        .context("the workforce has no policy")?
        .policy;
    let target = policy.merge.target.as_str();
    let repository = wf_vcs::bare_repository(&data.workforce(&code.workforce));
    let key_file = data.principal_key(&code.workforce);
    let was_here_before = data.joining_principal(&code.workforce)?.is_some();
    if was_here_before {
        data.settle_joining_principal(&code.workforce, principal)?;
    }
    let principal_key = if principal == member_key.key() {
        Some(key_file.display().to_string())
    } else {
        // A device invite: the device acts for the principal who invited it. A key that signs
        // for no member was made for this join; one of a member was put here on purpose.
        if !was_here_before && state.member(&member_key.key()).is_none() {
            std::fs::remove_file(&key_file).with_context(|| {
                format!(
                    "removing {}, which this join does not need",
                    key_file.display()
                )
            })?;
        }
        None
    };
    emit(
        json,
        &JoinView {
            workforce: code.workforce.to_string(),
            device: device.to_string(),
            name: profile.name.clone(),
            kept_profile: (profile != asked).then(|| profile.clone()),
            principal: state.actor_label(&Actor::Principal(principal)),
            events: state.event_count(),
            has_target: wf_vcs::GitCli::open(&repository)
                .and_then(|git| git.branch_head(target))
                .is_ok(),
            missing_git_config: match wf_daemon::ensure_git_identity(
                policy.commits.attribution,
                &repository,
            ) {
                Err(wf_vcs::VcsError::NotConfigured { key, .. }) => Some(key.to_string()),
                // Without a repository the daemon finds out once it made one.
                Ok(()) | Err(_) => None,
            },
            target: target.to_string(),
            repository: repository.display().to_string(),
            principal_key,
            replaces_key: state.replaced_keys(principal).next().is_some(),
        },
        render_join,
    )
}

/// The commands in it work in the order they are in.
fn render_join(view: &JoinView) -> String {
    let JoinView {
        principal,
        repository,
        target,
        ..
    } = view;
    let mut out = format!(
        "joined workforce {} as {} ({principal}) with {} events\n",
        view.workforce, view.name, view.events,
    );
    if let Some(kept) = &view.kept_profile {
        let agents = kept
            .agents
            .iter()
            .map(|(agent, sessions)| format!("{agent}={sessions}"))
            .collect::<Vec<_>>();
        let agents = if agents.is_empty() {
            "no agents".to_string()
        } else {
            format!("the agents {}", agents.join(", "))
        };
        out.push_str(&format!(
            "this machine had joined already, so the flags of this join were not used: it is still called {}, with {agents}, `--max-sessions {}` and the hardware `{}`; `wf device edit` changes that\n",
            kept.name,
            kept.max_sessions,
            kept.hardware,
        ));
    }
    if let Some(key) = &view.principal_key {
        let who = if view.replaces_key {
            format!("you go on as {principal} with a new key")
        } else {
            format!("you are a new member, {principal}")
        };
        out.push_str(&format!(
            "{who}; your principal key is {key}: keep a copy, nothing else signs as you\n",
        ));
    }
    if let Some(key) = &view.missing_git_config {
        out.push_str(&format!(
            "git has no `{key}` on this machine, and agents cannot commit without it, so none starts work here until you set it:\n  \
             git config --global {key} '<value>'\n",
        ));
    }
    out.push_str(&format!(
        "wf's repository is {repository}; the daemon keeps it current with the other devices. ",
    ));
    let when = if view.has_target {
        "To work from a checkout of the project, in it run:".to_string()
    } else {
        format!(
            "{target} is not in it yet: the daemon (`wf daemon start`) fetches it from a device whose daemon runs. \
             To work from a checkout of the project, wait until this prints a commit:\n  \
             git -C {repository} rev-parse --verify {target}\n\
             then run in the checkout:"
        )
    };
    out.push_str(&format!(
        "{when}\n  git remote add -t {target} wf {repository}\n  git fetch wf\n"
    ));
    out
}

/// The name of this machine, for the device profile.
pub(crate) fn host_name() -> String {
    let name = rustix::system::uname()
        .nodename()
        .to_string_lossy()
        .trim()
        .to_owned();
    if name.is_empty() {
        "this-machine".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synced(label: &str, route: Option<Route>) -> PeerSync {
        PeerSync {
            device: wf_core::identity::DeviceSigner::from_bytes(&[1; 32])
                .unwrap()
                .key(),
            label: label.to_string(),
            outcome: PeerOutcome::Synced {
                sent: 3,
                received: 12,
                rejected: 0,
                route,
            },
        }
    }

    /// What `wf join` says on a machine whose repository of the workforce is at `repository`.
    fn joined(repository: &Path, has_target: bool, missing: Option<&str>) -> String {
        render_join(&join_view(repository, has_target, missing))
    }

    fn join_view(repository: &Path, has_target: bool, missing: Option<&str>) -> JoinView {
        JoinView {
            workforce: "kjfllqz46iux".to_string(),
            device: "device".to_string(),
            name: "vm".to_string(),
            principal: "@ada".to_string(),
            events: 12,
            repository: repository.display().to_string(),
            principal_key: None,
            replaces_key: false,
            kept_profile: None,
            target: "main".to_string(),
            has_target,
            missing_git_config: missing.map(str::to_string),
        }
    }

    /// The lines of `text` that are commands.
    fn commands(text: &str) -> Vec<&str> {
        text.lines()
            .filter_map(|line| line.strip_prefix("  "))
            .collect()
    }

    #[test]
    fn the_commands_a_join_prints_work_in_their_order_in_a_checkout() {
        use wf_vcs::testing::{TestRepository, git_in};

        let project = TestRepository::new();
        let checkout = tempfile::tempdir().unwrap();
        git_in(checkout.path(), &["init", "--quiet"]);
        let bare = project.root.path().join("wf-git");
        wf_vcs::GitCli::create_bare_repository(
            &bare,
            "main",
            Some(&project.directory()),
            wf_vcs::Upstream::Wf,
        )
        .unwrap();
        let said = joined(&bare, true, None);
        assert_eq!(commands(&said).len(), 2, "{said}");
        for command in commands(&said) {
            let ran = std::process::Command::new("sh")
                .args(["-c", command])
                .current_dir(checkout.path())
                .output()
                .unwrap();
            assert!(ran.status.success(), "{command}: {ran:?}");
        }
        assert_eq!(
            git_in(checkout.path(), &["rev-parse", "wf/main"]),
            project.main().to_string()
        );
    }

    #[test]
    fn a_join_that_could_not_fetch_the_target_says_what_to_wait_for_before_the_fetch() {
        let said = joined(Path::new("/data/git"), false, None);
        assert!(said.contains("main is not in it yet"), "{said}");
        assert!(said.contains("`wf daemon start`"), "{said}");
        assert_eq!(
            commands(&said),
            [
                "git -C /data/git rev-parse --verify main",
                "git remote add -t main wf /data/git",
                "git fetch wf"
            ]
        );
    }

    #[test]
    fn a_join_run_again_with_other_flags_says_what_the_machine_is_called_and_that_it_used_none() {
        let mut view = join_view(Path::new("/data/git"), true, None);
        assert!(!render_join(&view).contains("not used"));
        view.kept_profile = Some(DeviceProfile {
            name: "vm".to_string(),
            hardware: "os:linux".to_string(),
            agents: parse_agents(&["coder=2".to_string()]).unwrap(),
            max_sessions: 3,
        });
        let said = render_join(&view);
        for part in [
            "flags of this join were not used",
            "still called vm",
            "coder=2",
            "--max-sessions 3",
            "`wf device edit`",
        ] {
            assert!(said.contains(part), "{part}: {said}");
        }
    }

    #[test]
    fn a_join_says_what_git_lacks_for_agents_to_commit_and_the_command_that_sets_it() {
        let said = joined(Path::new("/data/git"), true, Some("user.email"));
        assert_eq!(
            commands(&said)[0],
            "git config --global user.email '<value>'",
            "{said}"
        );
    }

    #[test]
    fn a_sync_says_whether_each_device_was_reached_directly_or_through_a_relay() {
        let peers = [
            synced("desktop", Some(Route::Direct)),
            synced("vm", Some(Route::Relayed)),
            synced("server", None),
        ];
        let view = SyncView {
            device: "laptop".to_string(),
            peers: peers.iter().map(PeerView::from).collect(),
            events: 20,
            serving: false,
        };
        assert_eq!(
            render(&view),
            "desktop (direct): sent 3, received 12 events\n\
             vm (relayed): sent 3, received 12 events\n\
             server: sent 3, received 12 events\n\
             20 events known\n"
        );
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["peers"][0]["route"], "direct");
        assert_eq!(json["peers"][1]["route"], "relayed");
        assert_eq!(json["peers"][2]["route"], serde_json::Value::Null);
    }
}
