//! The holds that stand, as `wf status` and the dashboard show them.

use jiff::Timestamp;
use serde::Serialize;
use wf_core::hold::{Hold, HoldScope};
use wf_core::identity::Actor;
use wf_core::state::State;

use super::{device_name, timestamp};

/// A hold that stands: on what, by whom, since when and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HoldView {
    /// The id of the event that placed it.
    pub id: String,
    #[serde(flatten)]
    pub scope: HoldScopeView,
    pub by: String,
    pub since: Timestamp,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum HoldScopeView {
    Workforce,
    Device {
        device: String,
        /// The device's name, or its short key while it has none.
        name: String,
    },
}

impl HoldView {
    /// `the workforce`, `device laptop`.
    pub fn scope_name(&self) -> String {
        match &self.scope {
            HoldScopeView::Workforce => "the workforce".to_string(),
            HoldScopeView::Device { name, .. } => format!("device {name}"),
        }
    }

    /// The command that lifts it: `wf resume`, `wf resume --device laptop`.
    pub fn resume_command(&self) -> String {
        match &self.scope {
            HoldScopeView::Workforce => "wf resume".to_string(),
            HoldScopeView::Device { name, .. } if name.contains(char::is_whitespace) => {
                format!("wf resume --device '{name}'")
            }
            HoldScopeView::Device { name, .. } => format!("wf resume --device {name}"),
        }
    }
}

pub fn hold_view(state: &State, hold: &Hold) -> HoldView {
    HoldView {
        id: hold.id.to_string(),
        scope: match hold.scope {
            HoldScope::Workforce => HoldScopeView::Workforce,
            HoldScope::Device(device) => HoldScopeView::Device {
                device: device.to_string(),
                name: device_name(state, device),
            },
        },
        by: state.actor_label(&Actor::Principal(hold.by)),
        since: timestamp(hold.placed),
        note: hold.note.clone(),
    }
}

/// The holds that stand, the oldest first.
pub fn hold_views(state: &State) -> Vec<HoldView> {
    state
        .holds()
        .into_iter()
        .map(|hold| hold_view(state, hold))
        .collect()
}

/// `the workforce`, `device laptop`: what a hold of `scope` is on.
pub fn scope_name(state: &State, scope: HoldScope) -> String {
    match scope {
        HoldScope::Workforce => "the workforce".to_string(),
        HoldScope::Device(device) => format!("device {}", device_name(state, device)),
    }
}
