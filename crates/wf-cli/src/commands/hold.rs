//! `wf hold` and `wf resume`: pause work on the workforce or one device, and let it go on.

use crate::report::advised;
use serde::Serialize;
use wf_core::event::{EventBody, HoldLifted, HoldPlaced};
use wf_core::hold::HoldScope;
use wf_core::id::SessionId;
use wf_core::identity::DeviceKey;
use wf_core::lifecycle::AfterStop;
use wf_core::remedy::Remedy;
use wf_core::state::State;

use super::{Done, emit};
use crate::cli::HoldArgs;
use crate::view;
use crate::workspace::Workspace;

pub(super) fn hold(json: bool, workspace: &mut Workspace, args: HoldArgs) -> anyhow::Result<()> {
    if workspace.session().is_some() {
        return Err(advised(
            "an agent session cannot place a hold",
            Remedy::run("ask your principal to run it", "wf hold"),
        ));
    }
    let own = workspace.device_key();
    let scope = scope(workspace.state(), own, args.device.as_ref())?;
    let state = workspace.state();
    let stopping: Vec<SessionId> = match (args.stop, scope) {
        (false, _) => Vec::new(),
        (true, HoldScope::Device(device)) if device != own => {
            return Err(advised(
                "`--stop` stops the sessions of this machine only",
                Remedy::run(
                    format!("run it on {}", state.device_name(device)),
                    "wf hold --device --stop",
                ),
            ));
        }
        (true, HoldScope::Workforce | HoldScope::Device(_)) => state
            .live_sessions()
            .filter(|session| session.device() == own)
            .map(|session| session.id())
            .collect(),
    };
    let elsewhere = match (args.stop, scope) {
        (true, HoldScope::Workforce) => state
            .live_sessions()
            .filter(|session| session.device() != own)
            .count(),
        (true, HoldScope::Device(_)) | (false, _) => 0,
    };
    let held = view::scope_name(state, scope);
    let note = args
        .note
        .map(|note| note.trim().to_string())
        .filter(|note| !note.is_empty());
    // Placed first, so that nothing starts in the slots the stopped sessions free.
    let event = workspace.author(EventBody::HoldPlaced(HoldPlaced { scope, note }))?;
    for session in &stopping {
        workspace.stop_session(*session, AfterStop::Hold)?;
    }
    let mut message = format!("held {held}; `wf resume` lets work go on");
    if !stopping.is_empty() {
        message.push_str(&format!(
            "\nstopped {} of this machine",
            sessions(stopping.len())
        ));
    }
    if elsewhere > 0 {
        message.push_str(&format!(
            "\n{} on other machines go on until they end",
            sessions(elsewhere)
        ));
    }
    emit(
        json,
        &Done {
            message,
            event: Some(event.id().to_string()),
            session: None,
            item: None,
        },
        |done| format!("{}\n", done.message),
    )
}

#[derive(Serialize)]
pub struct Resumed {
    pub message: String,
    /// The events that lifted the holds, one per hold.
    pub events: Vec<String>,
}

pub(super) fn resume(
    json: bool,
    workspace: &mut Workspace,
    device: Option<Option<String>>,
) -> anyhow::Result<()> {
    if workspace.session().is_some() {
        return Err(advised(
            "an agent session cannot lift a hold",
            Remedy::run("ask your principal to run it", "wf resume"),
        ));
    }
    let scope = scope(workspace.state(), workspace.device_key(), device.as_ref())?;
    let state = workspace.state();
    let held = view::scope_name(state, scope);
    let standing: Vec<_> = state
        .holds()
        .into_iter()
        .filter(|hold| hold.scope == scope)
        .map(|hold| hold.id)
        .collect();
    let mut events = Vec::new();
    for hold in standing {
        let event = workspace.author_without_refresh(EventBody::HoldLifted(HoldLifted { hold }))?;
        events.push(event.id().to_string());
    }
    workspace.refresh()?;
    let mut message = match events.len() {
        0 => format!("no hold on {held} stands"),
        1 => format!("lifted the hold on {held}"),
        lifted => format!("lifted {lifted} holds on {held}"),
    };
    // Other holds that still keep this machine from starting anything.
    let own = workspace.device_key();
    let state = workspace.state();
    for other in state.holds() {
        let flag = match other.scope {
            HoldScope::Workforce => "",
            HoldScope::Device(device) if device == own => " --device",
            HoldScope::Device(_) => continue,
        };
        message.push_str(&format!(
            "\nwork here stays held by the hold on {} ({}); `wf resume{flag}` lifts it",
            view::scope_name(state, other.scope),
            view::hold_view(state, other).by,
        ));
    }
    emit(json, &Resumed { message, events }, |resumed| {
        format!("{}\n", resumed.message)
    })
}

/// The workforce without `--device`; this machine with a bare `--device`; else the device named.
fn scope(
    state: &State,
    own: DeviceKey,
    device: Option<&Option<String>>,
) -> anyhow::Result<HoldScope> {
    match device {
        None => Ok(HoldScope::Workforce),
        Some(None) => Ok(HoldScope::Device(own)),
        Some(Some(text)) => Ok(HoldScope::Device(resolve_device(state, text)?)),
    }
}

/// A device by its name or the start of its key, as `wf device list` shows them.
fn resolve_device(state: &State, text: &str) -> anyhow::Result<DeviceKey> {
    let wanted = text.to_lowercase();
    let by_key = wanted.len() >= wf_core::id::MIN_PREFIX_LEN;
    let matches: Vec<DeviceKey> = state
        .devices()
        .filter(|info| {
            info.profile
                .is_some_and(|profile| profile.name.to_lowercase() == wanted)
                || (by_key && info.device.to_string().starts_with(&wanted))
        })
        .map(|info| info.device)
        .collect();
    match matches.as_slice() {
        [device] => Ok(*device),
        [] => {
            return Err(advised(
                format!("there is no device `{text}`"),
                Remedy::run("see the devices", "wf device list"),
            ));
        }
        several => {
            return Err(advised(
                format!("`{text}` names {} devices", several.len()),
                Remedy::new("use more of its key"),
            ));
        }
    }
}

fn sessions(count: usize) -> String {
    match count {
        1 => "1 session".to_string(),
        count => format!("{count} sessions"),
    }
}
