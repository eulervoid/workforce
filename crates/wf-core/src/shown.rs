//! What a principal is shown of where a task is. Nothing here is stored: it is a function of the
//! state.

use std::fmt;
use std::str::FromStr;

use serde::{Serialize, Serializer};

use crate::id::TaskId;
use crate::item::TaskState;
use crate::review::ReviewStatus;
use crate::state::State;

/// Where a task is, as lists and details show it. [`TaskState`] is what the log stores and what
/// built-in behaviour keys on; this tells the work in `review` that waits for a verdict from the
/// work that only has to merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ShownState {
    Draft,
    Open,
    Active,
    /// The submitted work waits for a verdict.
    Review,
    /// The submitted work is approved, or needs no review, and is on its way into the target
    /// branch, also while something keeps it from merging.
    Merging,
    Done,
    Cancelled,
}

impl ShownState {
    /// Every shown state, in the order tasks are listed and grouped in.
    pub const ALL: [ShownState; 7] = [
        ShownState::Draft,
        ShownState::Open,
        ShownState::Active,
        ShownState::Review,
        ShownState::Merging,
        ShownState::Done,
        ShownState::Cancelled,
    ];

    /// How a task in `state` is shown, given where the review of its submitted work stands.
    pub fn new(state: TaskState, review: Option<&ReviewStatus>) -> Self {
        match state {
            TaskState::Draft => ShownState::Draft,
            TaskState::Open => ShownState::Open,
            TaskState::Active => ShownState::Active,
            TaskState::Review => match review {
                Some(
                    ReviewStatus::NotNeeded { commit: Some(_) }
                    | ReviewStatus::Approved { commit: Some(_) }
                    // Merged already: only its move to `done` is still to come.
                    | ReviewStatus::Merged { .. },
                ) => ShownState::Merging,
                Some(
                    ReviewStatus::Awaiting { .. }
                    | ReviewStatus::ChangesRequested
                    | ReviewStatus::RoundLimitReached { .. }
                    // Without a commit there is nothing to merge.
                    | ReviewStatus::NotNeeded { commit: None }
                    | ReviewStatus::Approved { commit: None },
                )
                | None => ShownState::Review,
            },
            TaskState::Done => ShownState::Done,
            TaskState::Cancelled => ShownState::Cancelled,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            ShownState::Draft => "draft",
            ShownState::Open => "open",
            ShownState::Active => "active",
            ShownState::Review => "review",
            ShownState::Merging => "merging",
            ShownState::Done => "done",
            ShownState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        match self {
            ShownState::Done | ShownState::Cancelled => true,
            ShownState::Draft
            | ShownState::Open
            | ShownState::Active
            | ShownState::Review
            | ShownState::Merging => false,
        }
    }
}

impl fmt::Display for ShownState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("`{0}` is not a state; one of draft, open, active, review, merging, done, cancelled")]
pub struct ShownStateError(pub String);

impl FromStr for ShownState {
    type Err = ShownStateError;

    fn from_str(text: &str) -> Result<Self, ShownStateError> {
        ShownState::ALL
            .into_iter()
            .find(|state| state.name() == text)
            .ok_or_else(|| ShownStateError(text.to_string()))
    }
}

/// By name. It is only ever written for a reader, never read back.
impl Serialize for ShownState {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl State {
    /// How `task` is shown; `None` when it is unknown.
    pub fn shown_state(&self, task: TaskId) -> Option<ShownState> {
        let state = self.task(task)?.state();
        // Only the review status of a task in `review` tells anything apart.
        let review = (state == TaskState::Review)
            .then(|| self.review_status(task))
            .flatten();
        Some(ShownState::new(state, review.as_ref()))
    }
}
