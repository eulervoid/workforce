//! The commits the log names and where the branch of each task belongs, which a device needs to
//! fetch the commits it lacks and to keep the task refs of its repository. Pure: the daemon asks
//! git what is present and carries out the rest.

use serde::{Deserialize, Serialize};

use crate::id::{SessionId, TaskId};
use crate::identity::DeviceKey;
use crate::item::TaskState;
use crate::session::{CommitId, SessionRole};
use crate::state::State;

/// Why a device needs a commit the log names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Naming {
    /// The head of a work session of a task that is not finished, named by one of its comments or
    /// by its end: the branch of the task, or work set apart from it.
    Head { item: TaskId, session: SessionId },
    /// The commit a task in review was submitted at, which a review and the merge start on.
    Submitted { item: TaskId },
    /// The tip of a target branch, the end of its chain in the log.
    Target,
}

/// A commit the log names, and the device that wrote the event, which has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedCommit {
    pub commit: CommitId,
    pub author: DeviceKey,
    pub naming: Naming,
}

/// A commit the log names that this device lacks, and how fetching it goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitedCommit {
    pub named: NamedCommit,
    pub fetching: Fetching,
}

/// How fetching a commit this device lacks goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fetching {
    /// Not asked for yet, or still being asked for.
    Underway,
    /// No device it was asked of had it or could be reached: it is asked for again now and then,
    /// and what starts on it waits.
    Unavailable {
        /// When it was found unavailable, in milliseconds since the Unix epoch.
        since_ms: u64,
    },
}

/// The head a work session had when the log last named one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadOf {
    pub session: SessionId,
    pub device: DeviceKey,
    pub commit: CommitId,
}

/// The heads the log names for the work on a task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskHeads {
    pub item: TaskId,
    /// The task is done or cancelled, or the holder's head is merged: its refs and its agent
    /// repository are no longer needed. Merged counts before the task is moved to done, or a
    /// device would bring back the branch the merge removed in between.
    pub finished: bool,
    /// Every work session of the task, which may have a ref of work set apart.
    pub sessions: Vec<SessionId>,
    /// The head `wf/<task>` is at: that of the session holding the claim, or of the work session
    /// that named a head last when none holds it.
    pub holder: Option<HeadOf>,
    /// The heads of the other work sessions that differ from the holder's. Whether one is an
    /// ancestor of the holder's, and so nothing is lost, only git knows.
    pub others: Vec<HeadOf>,
}

fn head_of(session: &crate::session::Session) -> Option<HeadOf> {
    session.head().map(|commit| HeadOf {
        session: session.id(),
        device: session.device(),
        commit,
    })
}

impl State {
    /// The commits that something on a device still needs: the heads of tasks that are not
    /// finished (the holder's, and the others' to keep apart), the commit a task in review
    /// was submitted at, which its reviews and its merge start on, and the tip of each target, also
    /// of one left, whose last merge every device takes. What finished tasks or heads rewritten away once named, or verdicts on them, is not
    /// here: no device is asked for it.
    pub fn named_commits(&self) -> Vec<NamedCommit> {
        let mut named = Vec::new();
        for heads in self.task_heads().iter().filter(|heads| !heads.finished) {
            for head in heads.holder.iter().chain(&heads.others) {
                named.push(NamedCommit {
                    commit: head.commit,
                    author: head.device,
                    naming: Naming::Head {
                        item: heads.item,
                        session: head.session,
                    },
                });
            }
        }
        for item in self.live_tasks() {
            let id = item.id();
            let state = item.state();
            if state.is_terminal() {
                continue;
            }
            if state == TaskState::Review
                && let Some((session, _)) = self.submitting_session(id)
                && let Some(commit) = session.head()
            {
                named.push(NamedCommit {
                    commit,
                    author: session.device(),
                    naming: Naming::Submitted { item: id },
                });
            }
        }
        for tip in self
            .targets()
            .into_keys()
            .filter_map(|target| self.target_tip(target))
        {
            named.push(NamedCommit {
                commit: tip.commit,
                author: tip.device,
                naming: Naming::Target,
            });
        }
        named
    }

    /// The heads that the work sessions of `item` named, the latest first: the first is where the
    /// next one starts ([`State::work_head`]).
    pub fn work_heads(&self, item: TaskId) -> Vec<HeadOf> {
        let mut named: Vec<&crate::session::Session> = self
            .sessions_of(item)
            .filter(|session| session.role() == SessionRole::Work)
            .collect();
        named.sort_by_key(|session| std::cmp::Reverse(session.head_order()));
        named.into_iter().filter_map(head_of).collect()
    }

    /// Where the work on each task that is not archived stands, as the log names the heads.
    pub fn task_heads(&self) -> Vec<TaskHeads> {
        self.live_tasks()
            .map(|item| {
                let id = item.id();
                let work = || {
                    self.sessions_of(id)
                        .filter(|session| session.role() == SessionRole::Work)
                };
                let holder = self
                    .holder(id, &SessionRole::Work)
                    .filter(|session| session.head().is_some())
                    .or_else(|| self.latest_head_session(id))
                    .and_then(head_of);
                let others = work()
                    .filter_map(head_of)
                    .filter(|head| {
                        holder.is_some_and(|holder| {
                            head.session != holder.session && head.commit != holder.commit
                        })
                    })
                    .collect();
                let merged = holder.is_some_and(|holder| {
                    item.merges().any(|merge| merge.reviewed == holder.commit)
                });
                TaskHeads {
                    item: id,
                    finished: merged || item.state().is_terminal(),
                    sessions: work().map(|session| session.id()).collect(),
                    holder,
                    others,
                }
            })
            .collect()
    }
}
