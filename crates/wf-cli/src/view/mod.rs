//! What commands print. Each view is a plain serializable struct: `--json` prints it inside a
//! versioned [`Envelope`], text output is rendered from the same struct in `render`.

mod agent;
mod blame;
mod bundle;
mod detail;
mod event;
mod hold;
mod inbox;
mod item;
mod merge;
mod search;
mod session;
mod status;

pub use agent::*;
pub use blame::*;
pub use bundle::*;
pub use detail::*;
pub use event::*;
pub use hold::*;
pub use inbox::*;
pub use item::*;
pub use merge::*;
pub use search::*;
pub use session::*;
pub use status::*;
pub use wf_daemon::{PullRequestView, waiting_at_origin};

use jiff::Timestamp;
use serde::Serialize;
use wf_core::hlc::Hlc;
use wf_core::identity::{Actor, AgentId, DeviceKey};
use wf_core::policy::BranchName;
use wf_core::resolve::MentionTarget;
use wf_core::state::State;

/// Bump when a view changes shape incompatibly. Snapshot tests pin the current shapes.
pub const SCHEMA_VERSION: u32 = 15;

#[derive(Serialize)]
pub struct Envelope<T> {
    pub schema: u32,
    pub data: T,
}

impl<T> Envelope<T> {
    pub fn new(data: T) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            data,
        }
    }
}

pub fn timestamp(hlc: Hlc) -> Timestamp {
    timestamp_ms(hlc.wall_ms())
}

/// A wall clock beyond the last year jiff counts is clamped to it.
pub fn timestamp_ms(millis: u64) -> Timestamp {
    i64::try_from(millis)
        .ok()
        .and_then(|millis| Timestamp::from_millisecond(millis).ok())
        .unwrap_or(Timestamp::MAX)
}

/// Who did something: what to call them, and which kind of actor they are, for the color.
#[derive(Clone, Serialize)]
pub struct ActorView {
    pub kind: ActorKind,
    pub label: String,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Principal,
    Agent,
    Daemon,
}

pub fn actor_view(state: &State, actor: &Actor) -> ActorView {
    let kind = match actor {
        Actor::Principal(_) => ActorKind::Principal,
        Actor::Agent { .. } => ActorKind::Agent,
        Actor::Daemon(_) => ActorKind::Daemon,
    };
    ActorView {
        kind,
        label: state.actor_label(actor),
    }
}

/// `@ada (3f9a2c)`: whose device it is and which one.
pub fn device_label(state: &State, device: DeviceKey) -> String {
    match state.principal_of(&device) {
        Some(principal) => format!(
            "{} ({})",
            state.actor_label(&Actor::Principal(principal)),
            device.fmt_short()
        ),
        None => device.fmt_short(),
    }
}

pub fn timestamp_now() -> Timestamp {
    Timestamp::now()
}

/// `target` where it is another than the policy's: what every task goes into is not worth naming.
fn not_the_policys(state: &State, target: &BranchName) -> Option<BranchName> {
    let policy_target = &state.policy()?.policy.merge.target;
    (target != policy_target).then(|| target.clone())
}

pub fn mention_view(state: &State, target: &MentionTarget) -> ActorView {
    let kind = match target {
        MentionTarget::Principal(_) => ActorKind::Principal,
        MentionTarget::Agent(_) | MentionTarget::Session(_) => ActorKind::Agent,
    };
    ActorView {
        kind,
        label: mention_label(state, target),
    }
}

pub fn mention_label(state: &State, target: &MentionTarget) -> String {
    match target {
        MentionTarget::Principal(key) => state.actor_label(&Actor::Principal(*key)),
        MentionTarget::Agent(agent) => {
            let handle = state.member(&agent.principal).map_or_else(
                || agent.principal.fmt_short(),
                |member| member.handle.to_string(),
            );
            format!("@{handle}/{}", agent.name)
        }
        MentionTarget::Session(session) => match state.session(*session) {
            Some(folded) => format!(
                "{}/{}",
                mention_label(state, &MentionTarget::Agent(folded.agent().clone())),
                wf_core::id::HashId::short(session)
            ),
            None => wf_core::id::HashId::short(session),
        },
    }
}

/// `coder` for an agent of the principal of the device `own`, `@bob/coder` for one of another
/// member: two members may each have a `coder`.
pub fn agent_name(state: &State, agent: &AgentId, own: DeviceKey) -> String {
    if state.principal_of(&own) == Some(agent.principal) {
        agent.name.to_string()
    } else {
        mention_label(state, &MentionTarget::Agent(agent.clone()))
    }
}

/// A history line for `wf task show --history`: like [`event_view`] but with the values written,
/// so an edit that lost a concurrent write is still readable.
fn set_change<T: std::fmt::Display>(change: &wf_core::crdt::SetChange<T>) -> String {
    match change {
        wf_core::crdt::SetChange::Add(value) => format!("+{value}"),
        wf_core::crdt::SetChange::Remove { value, .. } => format!("-{value}"),
    }
}
