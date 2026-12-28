//! `wf device remove`: a machine that was lost, sold or replaced leaves the workforce.

use std::fmt::Write;

use anyhow::{Context, bail};
use serde::Serialize;
use wf_core::event::{DeviceRemoved, EventBody};
use wf_core::id::HashId;
use wf_core::identity::{Actor, DeviceKey, Role, Signed};
use wf_core::state::State;
use wf_daemon::{PeerOutcome, PeerSync, RemovalNotice};

use crate::cli::DeviceRemoveArgs;
use crate::commands::emit;
use crate::devices::resolve_device;
use crate::interactive::{Mode, confirm};
use crate::network::{OnlineLog, REFUSED_AS_REMOVED, network_for};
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

fn unreached(state: &State, results: &[PeerSync], removed: DeviceKey) -> Vec<UnreachedDevice> {
    results
        .iter()
        .filter(|result| result.device != removed)
        .filter_map(|result| {
            Some(UnreachedDevice {
                device: state.device_name(result.device),
                error: failure(result)?,
            })
        })
        .collect()
}

/// What to do when `device`, called `name`, held a copy of the principal key of its member: only
/// a fork leaves the key behind.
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
            format!("ask the founder to leave the key out: `wf fork --exclude @{handle}`"),
        ),
        (false, Role::Founder | Role::Owner | Role::Member) => (
            format!("the principal key of @{handle}"),
            format!("leave the key out: `wf fork --exclude @{handle}`"),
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
            unreached: unreached(state, results, device),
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

pub fn remove(
    json: bool,
    mode: Mode,
    workspace: Workspace,
    args: &DeviceRemoveArgs,
) -> anyhow::Result<()> {
    let network = network_for(args.relay.as_deref())?;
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
    // Before anything is said or synced, and again when it is written.
    workspace.state().check_policy(&body)?;
    let notice = workspace.data.removal_notice(&workspace.workforce());

    if !json {
        eprintln!("syncing first, so that as much as possible of its work counts");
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
    let mut consequences = Consequences::of(&state, own, device, &results)?;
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

    let reached = results
        .iter()
        .filter(|result| result.device != device && result.reached())
        .map(|result| (result.device, result.label.clone()))
        .collect();
    let (event, told) = log.author(body, reached)?;
    // Those that synced before, and could not be told of the removal now.
    let not_told = unreached(&state, &told, device);
    if !json {
        for UnreachedDevice { device, error } in &not_told {
            eprintln!("{device} was not told, so it answers {name} until it syncs: {error}");
        }
    }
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
