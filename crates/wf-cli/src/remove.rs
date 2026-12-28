//! `wf device remove`: a machine that was lost, sold or replaced leaves the workforce; and
//! `wf members remove`: a member does, with all their machines.

use std::collections::BTreeSet;
use std::fmt::Write;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::event::{DeviceRemoved, Event, EventBody, MemberRemoved};
use wf_core::id::HashId;
use wf_core::identity::{Actor, DeviceKey, PrincipalKey, Role, Signed};
use wf_core::policy::MergeMode;
use wf_core::remedy::Remedy;
use wf_core::state::{Member, State};
use wf_core::supervision::WaitsOn;
use wf_daemon::{PeerOutcome, PeerSync, RemovalNotice};

use crate::cli::{DeviceRemoveArgs, MemberRemoveArgs};
use crate::commands::emit;
use crate::devices::resolve_device;
use crate::interactive::{Mode, confirm};
use crate::network::{OnlineLog, REFUSED_AS_REMOVED, network_for};
use crate::report::advised;
use crate::workspace::Workspace;

#[derive(Serialize)]
pub struct RemovedView {
    pub device: String,
    pub name: String,
    /// The member whose machine it was.
    pub principal: String,
    /// The event that removed it.
    pub event: String,
    #[serde(flatten)]
    pub consequences: Consequences,
}

/// What comes with the removal, told before it is written.
#[derive(Serialize)]
pub struct Consequences {
    /// The live sessions of the machine, which end.
    pub ended_sessions: usize,
    /// Why the machine itself did not sync, so that what it wrote since it last did is void.
    /// Absent when it did.
    pub not_synced: Option<String>,
    /// The other devices that did not sync: they answer the machine until they do.
    pub unreached: Vec<UnreachedDevice>,
    /// What the removal does not help against: the log does not say which machines hold a copy of
    /// a principal key.
    pub key_warning: String,
}

#[derive(Serialize)]
pub struct UnreachedDevice {
    pub device: String,
    pub error: String,
}

/// Why `result` is no sync; `None` when it is one.
fn failure(result: &PeerSync) -> Option<String> {
    match &result.outcome {
        PeerOutcome::Synced { .. } => None,
        PeerOutcome::NoAnswer(reason) => Some(reason.clone()),
        PeerOutcome::Removed(_) => Some(REFUSED_AS_REMOVED.to_string()),
    }
}

/// Those of the devices that `matches` with which `results` has no sync.
fn unreached(
    state: &State,
    results: &[PeerSync],
    matches: impl Fn(DeviceKey) -> bool,
) -> Vec<UnreachedDevice> {
    results
        .iter()
        .filter(|result| matches(result.device))
        .filter_map(|result| {
            Some(UnreachedDevice {
                device: state.device_name(result.device),
                error: failure(result)?,
            })
        })
        .collect()
}

/// What to do when `device`, called `name`, held a copy of the principal key of its member: only
/// the removal of the member leaves the key behind, and for the founder's only a fork.
fn key_warning(
    state: &State,
    own: DeviceKey,
    device: DeviceKey,
    name: &str,
) -> anyhow::Result<String> {
    let principal = state
        .principal_of(&device)
        .context("the machine belongs to no member")?;
    let member = state
        .member(&principal)
        .context("the machine belongs to no member")?;
    let handle = &member.handle;
    let is_own = state.principal_of(&own) == Some(principal);
    let (whose, then) = match (is_own, member.role) {
        (true, Role::Founder) => (
            "your principal key".to_string(),
            "fork the workforce with a new one: `wf fork --new-principal`".to_string(),
        ),
        (true, Role::Owner | Role::Member) => (
            "your principal key".to_string(),
            format!(
                "ask an owner to remove you with that key, `wf members remove @{handle}`, and to \
                 invite you as a new member"
            ),
        ),
        (false, Role::Founder) => (
            format!("the principal key of @{handle}"),
            format!("leave the key out: `wf fork --exclude @{handle}`"),
        ),
        (false, Role::Owner | Role::Member) => (
            format!("the principal key of @{handle}"),
            format!("remove them with that key: `wf members remove @{handle}`"),
        ),
    };
    Ok(format!(
        "if {name} held a copy of {whose}, removing it is not enough, as whoever has the key can \
         add machines again; then {then}"
    ))
}

impl Consequences {
    fn of(
        state: &State,
        own: DeviceKey,
        device: DeviceKey,
        results: &[PeerSync],
    ) -> anyhow::Result<Self> {
        let name = state.device_name(device);
        Ok(Self {
            ended_sessions: state
                .live_sessions()
                .filter(|session| session.device() == device)
                .count(),
            not_synced: results
                .iter()
                .find(|result| result.device == device)
                .and_then(failure),
            unreached: unreached(state, results, |other| other != device),
            key_warning: key_warning(state, own, device, &name)?,
        })
    }

    fn told(&self, name: &str, principal: &str) -> String {
        let mut out = format!(
            "removing {name} of {principal}: no device answers it any more, and it cannot join \
             again with its key\n"
        );
        match self.ended_sessions {
            0 => {}
            1 => out.push_str("  its session ends, and other machines can take the task\n"),
            several => {
                let _ = writeln!(
                    out,
                    "  its {several} sessions end, and other machines can take their tasks"
                );
            }
        }
        if let Some(error) = &self.not_synced {
            let _ = writeln!(
                out,
                "  {name} did not sync, so what it wrote that has not arrived here is void: {error}"
            );
        }
        for UnreachedDevice { device, error } in &self.unreached {
            let _ = writeln!(
                out,
                "  {device} did not sync, so it answers {name} until it does: {error}"
            );
        }
        let _ = writeln!(out, "  {}", self.key_warning);
        out
    }
}

/// The other devices, synced with before a removal is written: what it has seen counts.
struct Removing {
    log: OnlineLog,
    results: Vec<PeerSync>,
    state: State,
    body: EventBody,
}

impl Removing {
    /// Syncs with every device the log of `workspace` knows, once `body`, the removal, may be
    /// written; `whose` work may count for it.
    fn after_sync(
        json: bool,
        workspace: Workspace,
        relay: Option<&str>,
        body: EventBody,
        whose: &str,
    ) -> anyhow::Result<Self> {
        let network = network_for(relay)?;
        let own = workspace.device_key();
        // Before anything is said or synced, and again when it is written.
        workspace.state().check_policy(&body)?;
        let notice = workspace.data.removal_notice(&workspace.workforce());
        if !json {
            eprintln!("syncing first, so that as much as possible of {whose} work counts");
        }
        let mut log = OnlineLog::open(workspace, network)?;
        let results = log.sync()?;
        let state = log.state()?;
        if let Some(by) = RemovalNotice::at(notice).removed_by(&state, own) {
            bail!(
                "this machine was removed by {}, so it cannot remove another",
                state.actor_label(&Actor::Principal(by))
            );
        }
        state.check_policy(&body)?;
        Ok(Self {
            log,
            results,
            state,
            body,
        })
    }

    /// Writes the removal and tells the devices that synced before, but for those `removed`, whose
    /// machines `name` says. Returns the event, and the devices that could not be told.
    fn write(
        mut self,
        json: bool,
        removed: &BTreeSet<DeviceKey>,
        name: &str,
    ) -> anyhow::Result<(Event, Vec<UnreachedDevice>)> {
        let reached = self
            .results
            .iter()
            .filter(|result| !removed.contains(&result.device) && result.reached())
            .map(|result| (result.device, result.label.clone()))
            .collect();
        let (event, told) = self.log.author(self.body, reached)?;
        let not_told = unreached(&self.state, &told, |device| !removed.contains(&device));
        if !json {
            for UnreachedDevice { device, error } in &not_told {
                eprintln!("{device} was not told, so it answers {name} until it syncs: {error}");
            }
        }
        Ok((event, not_told))
    }
}

pub fn remove_device(
    json: bool,
    mode: Mode,
    workspace: Workspace,
    args: &DeviceRemoveArgs,
) -> anyhow::Result<()> {
    let own = workspace.device_key();
    let device = resolve_device(workspace.state(), &args.device)?;
    let body = EventBody::DeviceRemoved(Signed::sign(
        &workspace.principal_signer()?,
        Some(workspace.workforce()),
        DeviceRemoved {
            device,
            written_by: own,
        },
    )?);
    let removing = Removing::after_sync(json, workspace, args.relay.as_deref(), body, "its")?;
    let state = &removing.state;
    let mut consequences = Consequences::of(state, own, device, &removing.results)?;
    let name = state.device_name(device);
    let principal = state
        .principal_of(&device)
        .map(|principal| state.actor_label(&Actor::Principal(principal)))
        .context("the machine belongs to no member")?;
    if !json {
        eprint!("{}", consequences.told(&name, &principal));
    }
    if mode == Mode::Interactive && !confirm(&format!("Remove {name}?"))? {
        bail!("{name} was not removed");
    }
    let (event, not_told) = removing.write(json, &[device].into(), &name)?;
    consequences.unreached.extend(not_told);
    emit(
        json,
        &RemovedView {
            device: device.to_string(),
            name,
            principal,
            event: event.id().to_base32(),
            consequences,
        },
        |view| format!("removed device {}\n", view.name),
    )
}

#[derive(Serialize)]
pub struct RemovedMemberView {
    /// `@bob`.
    pub member: String,
    pub principal: String,
    /// The event that removed them.
    pub event: String,
    #[serde(flatten)]
    pub consequences: MemberConsequences,
}

/// What comes with the removal of a member, told before it is written.
#[derive(Serialize)]
pub struct MemberConsequences {
    /// The names of their machines, which all are removed.
    pub devices: Vec<String>,
    /// The live sessions of their agents, which end.
    pub ended_sessions: usize,
    /// The blockers that waited on them or their agents, and wait on the owners from now on.
    pub blockers_for_owners: usize,
    /// Those of their machines that did not sync, so that what they wrote since they last did is
    /// void.
    pub not_synced: Vec<UnreachedDevice>,
    /// The other devices that did not sync: they answer the member's machines until they do.
    pub unreached: Vec<UnreachedDevice>,
    /// What stays open to them, as it is not wf that lets them in.
    pub stays_open: Vec<String>,
}

/// What only its own provider closes to a member, and what nobody can take back.
fn stays_open(state: &State) -> Vec<String> {
    let mode = state.policy().map(|document| &document.policy.merge.mode);
    let origin = match mode {
        Some(MergeMode::Origin { repository, .. }) => format!("the origin, {repository}"),
        Some(MergeMode::Local) | None => "the origin of the repository".to_string(),
    };
    vec![
        format!("{origin}: take their access to it away where it is hosted"),
        "logins you share with them, such as API keys and accounts of harnesses: replace them"
            .to_string(),
        "what their machines have already: the code, the transcripts and the log".to_string(),
    ]
}

impl MemberConsequences {
    fn of(state: &State, principal: PrincipalKey, results: &[PeerSync]) -> Self {
        let is_theirs = |device: DeviceKey| state.principal_of(&device) == Some(principal);
        let waited_on_them = |waits_on: &WaitsOn| match waits_on {
            WaitsOn::Principal(waited_on) => *waited_on == principal,
            WaitsOn::Agent(agent) => agent.principal == principal,
            WaitsOn::Supervisor | WaitsOn::Owners => false,
        };
        Self {
            devices: state
                .devices()
                .filter(|info| info.principal == principal && info.removed.is_none())
                .map(|info| state.device_name(info.device))
                .collect(),
            ended_sessions: state
                .live_sessions()
                .filter(|session| session.agent().principal == principal)
                .count(),
            blockers_for_owners: state
                .standing_blockers()
                .iter()
                .filter(|blocker| waited_on_them(&blocker.waits_on))
                .count(),
            not_synced: unreached(state, results, is_theirs),
            unreached: unreached(state, results, |device| !is_theirs(device)),
            stays_open: stays_open(state),
        }
    }

    fn told(&self, member: &str) -> String {
        let mut out = match self.devices.as_slice() {
            [] => format!("removing {member}, who has no machines left"),
            devices => format!(
                "removing {member} with all their machines ({}): no device answers these any more",
                devices.join(", ")
            ),
        };
        out.push_str(
            "\n  it cannot be undone; their tasks, drafts and comments stay, under their handle\n",
        );
        match self.ended_sessions {
            0 => {}
            1 => out.push_str("  the session of their agent ends, and others can take the task\n"),
            several => {
                let _ = writeln!(
                    out,
                    "  the {several} sessions of their agents end, and others can take the tasks"
                );
            }
        }
        match self.blockers_for_owners {
            0 => {}
            1 => out.push_str("  the blocker that waits on them waits on the owners\n"),
            several => {
                let _ = writeln!(
                    out,
                    "  the {several} blockers that wait on them wait on the owners"
                );
            }
        }
        for UnreachedDevice { device, error } in &self.not_synced {
            let _ = writeln!(
                out,
                "  {device} did not sync, so what it wrote that has not arrived here is void: {error}"
            );
        }
        for UnreachedDevice { device, error } in &self.unreached {
            let _ = writeln!(
                out,
                "  {device} did not sync, so it answers their machines until it does: {error}"
            );
        }
        out.push_str("  this stays open to them, as wf cannot close it:\n");
        for open in &self.stays_open {
            let _ = writeln!(out, "    - {open}");
        }
        out
    }
}

/// The member that `text` names, by `@bob`, `bob` or the start of their key, which tells two
/// members with one handle apart. One who was removed only when no member matches, so that the
/// caller is told so.
fn resolve_member(state: &State, text: &str) -> anyhow::Result<PrincipalKey> {
    let handle = text.strip_prefix('@').unwrap_or(text);
    let wanted = text.to_lowercase();
    let by_key = wanted.len() >= wf_core::id::MIN_PREFIX_LEN;
    let matches = |principal: &PrincipalKey, member: &Member| {
        member.handle.as_str() == handle || (by_key && principal.to_string().starts_with(&wanted))
    };
    let mut found: Vec<PrincipalKey> = state
        .members()
        .filter(|(principal, member)| matches(principal, member))
        .map(|(principal, _)| *principal)
        .collect();
    if found.is_empty() {
        found = state
            .former_members()
            .filter(|(principal, member, _)| matches(principal, member))
            .map(|(principal, _, _)| *principal)
            .collect();
    }
    match found.as_slice() {
        [principal] => Ok(*principal),
        [] => Err(advised(
            format!("there is no member `{text}`"),
            Remedy::run("see the members", "wf members"),
        )),
        several => Err(advised(
            format!("`{text}` names {} members", several.len()),
            Remedy::run("name one by their key, which this shows", "wf members"),
        )),
    }
}

pub fn remove_member(
    json: bool,
    mode: Mode,
    workspace: Workspace,
    args: &MemberRemoveArgs,
) -> anyhow::Result<()> {
    if workspace.session().is_some() {
        return Err(advised(
            "an agent session cannot remove a member",
            Remedy::run("ask an owner to run it", "wf members remove"),
        ));
    }
    let principal = resolve_member(workspace.state(), &args.member)?;
    // Whoever is no owner is told so also without a principal key at hand.
    if !workspace.state().is_owner(&workspace.principal()) {
        bail!("only an owner removes a member, and you are not one");
    }
    let body = EventBody::MemberRemoved(Signed::sign(
        &workspace.principal_signer()?,
        Some(workspace.workforce()),
        MemberRemoved {
            principal,
            written_by: workspace.device_key(),
        },
    )?);
    let removing = Removing::after_sync(json, workspace, args.relay.as_deref(), body, "their")?;
    let state = &removing.state;
    let member = state.principal_label(&principal);
    let mut consequences = MemberConsequences::of(state, principal, &removing.results);
    if !json {
        eprint!("{}", consequences.told(&member));
    }
    if mode == Mode::Interactive && !confirm(&format!("Remove {member}?"))? {
        bail!("{member} was not removed");
    }
    let theirs = state
        .devices()
        .filter(|info| info.principal == principal)
        .map(|info| info.device)
        .collect();
    let (event, not_told) = removing.write(json, &theirs, "their machines")?;
    consequences.unreached.extend(not_told);
    emit(
        json,
        &RemovedMemberView {
            member,
            principal: principal.to_string(),
            event: event.id().to_base32(),
            consequences,
        },
        |view| format!("removed member {}\n", view.member),
    )
}
