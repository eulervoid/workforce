//! What a fork writes on the tasks its parent was at work on. A pure function of the two states:
//! whoever founds the fork writes the events.

use crate::id::TaskId;
use crate::item::TaskState;
use crate::review::ReviewStatus;
use crate::shown::ShownState;
use crate::state::State;

/// A task that the history alone leaves in a state nothing in the fork stands behind, and where it
/// goes instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resettled {
    pub task: TaskId,
    pub to: TaskState,
    /// The comment that says why, written just before the move.
    pub why: String,
}

impl State {
    /// The tasks of `fork`, just founded from this workforce, that have to move. The sessions,
    /// reviews and merges of this workforce do not carry over, so nothing in the fork would go on
    /// with a task that is `active` or in `review`: it is open again, or done if its work was
    /// merged already. Any other task is where it was here, also when a verdict or the end of a
    /// session, which the fork does not read, brought it there.
    pub fn resettled_in(&self, fork: &State) -> Vec<Resettled> {
        fork.tasks_including_archived()
            .filter_map(|forked| {
                let id = forked.id();
                let task = self.task_including_archived(id)?;
                let review = self.review_status(id);
                let (to, outcome) = match (task.state(), &review) {
                    (TaskState::Review, Some(ReviewStatus::Merged { commit })) => (
                        TaskState::Done,
                        format!("Its work was merged already, as `{commit}`, so it is done."),
                    ),
                    (TaskState::Active | TaskState::Review, _) => (
                        TaskState::Open,
                        "Sessions, reviews and merges do not carry over, so it is open again."
                            .to_string(),
                    ),
                    (
                        state @ (TaskState::Draft
                        | TaskState::Open
                        | TaskState::Done
                        | TaskState::Cancelled),
                        _,
                    ) => (state, "It stays so.".to_string()),
                };
                if forked.state() == to {
                    return None;
                }
                let was = match ShownState::new(task.state(), review.as_ref()) {
                    ShownState::Active => "was being worked on".to_string(),
                    ShownState::Review => "was in review".to_string(),
                    ShownState::Merging => "was being merged".to_string(),
                    state @ (ShownState::Draft
                    | ShownState::Open
                    | ShownState::Done
                    | ShownState::Cancelled) => format!("was {state}"),
                };
                let last_commit = self
                    .work_head(id)
                    .map(|commit| format!(" The last commit of its work is `{commit}`."))
                    .unwrap_or_default();
                Some(Resettled {
                    task: id,
                    to,
                    why: format!(
                        "The workforce was forked while this task {was}. {outcome}{last_commit}"
                    ),
                })
            })
            .collect()
    }
}
