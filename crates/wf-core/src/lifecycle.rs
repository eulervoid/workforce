//! What follows from a session starting, ending and finishing a turn. Pure functions of the
//! state: the daemon asks and then writes the events.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::event::CommentKind;
use crate::graph::{Blocked, DependencyGraph};
use crate::hlc::Hlc;
use crate::id::{CommentId, HashId, SessionId, TaskId};
use crate::identity::Actor;
use crate::item::{Task, TaskEntry, TaskState};
use crate::policy::MergeMode;
use crate::review::{PendingMerge, ReviewStatus};
use crate::session::{CommitId, EndReason, MachineFault, Outcome, Session, SessionRole, Verdict};
use crate::state::State;

/// How an agent ends its session. The session ends after the agent's turn, and the agent writes
/// the end.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Finish {
    /// The work is done.
    Submit {
        note: Option<String>,
        /// The message of the one commit the work lands as, when the policy squashes.
        message: Option<String>,
    },
    /// The agent gives the item back.
    Release { note: Option<String> },
    /// A review session has given its verdict.
    Reviewed,
    /// A supervise session has resolved or escalated what it was started for.
    Supervised,
    /// A diagnose session has said what went wrong.
    Diagnosed,
}

/// Why a session ends now, without waiting for the agent. The daemon writes the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Interruption {
    /// The principal stops it.
    Stop(AfterStop),
    /// Someone moved the item to a state where it waits, such as review, while the agent worked.
    MovedOn,
    /// It waited too long or ran too long.
    TimedOut,
    /// The harness failed or exited, or the daemon could not run it.
    Failed { because: String },
    /// The daemon that ran it stopped; a later daemon ends the sessions it left live.
    Interrupted,
    /// The agent used up its nudges without progress. `last_message` is what it said last.
    GaveUp { turns: u32, last_message: String },
    /// The machine cannot carry the session. Nothing is commented: the inbox says once what is
    /// wrong with the machine, for all the sessions it ends.
    MachineFault(MachineFault),
    /// Its device was gone for longer than the lease, and a daemon of its principal takes over
    /// what it claimed.
    LeaseExpired,
    /// An earlier claim on the same thing arrived.
    Outclaimed,
}

/// What keeps the item of a session that the principal stops from starting again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AfterStop {
    /// A blocker by the principal, saying why, until a comment resolves it.
    Block { note: Option<String> },
    /// The hold the session is stopped for: nothing is written on the item.
    Hold,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    Finish(Finish),
    Interruption(Interruption),
}

/// The comment written just before a session ends, which says why it does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClosingNote {
    pub by: Actor,
    pub kind: CommentKind,
    pub text: String,
}

/// What is written when a session ends: the comments `message` and `note`, then the end by `actor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Closing {
    pub reason: EndReason,
    pub actor: Actor,
    /// The message for the squashed commit of a submission.
    pub message: Option<ClosingNote>,
    pub note: Option<ClosingNote>,
    /// For a work session, where its branch is: what a submission hands in, `None` when the branch
    /// has no commits of its own.
    pub head: Option<CommitId>,
}

/// Why reviewed work could not be merged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeFailure {
    /// The work conflicts with the target: the item goes back to work, and the next submission
    /// rebases the branch onto the target.
    Conflict,
    /// It may merge later: the target's checkout has changes, the target kept moving, or git
    /// failed. The dispatcher tries again.
    Transient,
}

/// What follows when checks fail on the merge result of an item's work, by its own fault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterFailedChecks {
    /// Each failed check becomes a change request and the item goes back to work, to `to`.
    BackToWork { to: TaskState },
    /// The checks failed `runs` times already since the principal last acted on the item: the
    /// principal decides instead.
    WaitsForPrincipal { runs: usize },
}

/// How many failed check runs send an item back to work before the next waits for the principal.
const FAILED_CHECK_RUNS_LIMIT: usize = 2;

/// Where a request for changes sends the submitted work of an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterChangesRequested {
    /// Back to work, in the same event: what every request for changes does under a review level
    /// without `max_rounds`, and a principal's always.
    BackToWork,
    /// An agent's review requests changes after the item had `rounds` rounds of them since the
    /// principal last acted on it, as many as its review level's `max_rounds` or more: the item
    /// stays in review and waits for the principal.
    WaitsForPrincipal { rounds: u32 },
}

/// How much of the last words of an agent that gave up goes into the comment, in characters.
const LAST_MESSAGE_LIMIT: usize = 600;

/// What happens to the item of a work session that ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfterEnd {
    /// The item stays where it is.
    Nothing,
    MoveTo(TaskState),
    /// The work needs no review: move the item to `wait_in` while the merge of `commit` waits
    /// for its turn, as a merge that may succeed later does, then merge it and move the item to
    /// `done`.
    MergeThenDone {
        commit: CommitId,
        wait_in: Option<TaskState>,
    },
}

/// What a session that continues after the daemon restarted is told first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resume {
    /// The session was working: the daemon restarted under it.
    AfterRestart,
    /// The session's last turn asked a blocker, so it was parked when the daemon stopped, even if
    /// the blocker is answered by now.
    AfterWait,
}

/// What to do for a request to merge the reviewed work of an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergePlan {
    /// The item is done: another request finished the merge, or the item was finished otherwise.
    Nothing,
    /// The commit is in the target branch already, as when the daemon stopped before it moved
    /// the item: move the item to `done`.
    MoveToDone,
    /// Merge the commit into the target branch, clean up the branch and move the item to `done`.
    Merge,
}

impl MergePlan {
    /// What the daemon does for a request to merge `commit`, the commit that was reviewed, of
    /// `item`.
    pub fn of(item: &Task, commit: CommitId) -> MergePlan {
        if item.state() == TaskState::Done {
            MergePlan::Nothing
        } else if item.merges().any(|merged| merged.reviewed == commit) {
            MergePlan::MoveToDone
        } else {
            MergePlan::Merge
        }
    }
}

/// What became of a pull request at the origin, as its forge says (merge mode `origin`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestState {
    Open {
        mergeable: Mergeable,
        waits_for: OriginWait,
        /// Whether auto-merge is on at the origin: it merges by itself once nothing holds it.
        auto_merge: bool,
    },
    /// Merged into the target as `commit`: a merge, or the last commit a squash or rebase made.
    Merged { commit: CommitId },
    /// Closed without merging.
    Closed,
}

/// Whether an open pull request merges into its target without conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Yes,
    Conflicting,
    /// The forge is still working it out, as after the target or the branch moved; ask again later.
    Unknown,
}

/// What an open pull request waits for before it merges, as its forge says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginWait {
    /// The origin itself: its checks run, or it works out whether the pull request may merge.
    Origin,
    /// Nothing holds it: it merges once it is merged at the origin, or by itself with auto-merge.
    Merge,
    /// A review the target's protection requires.
    Review,
    /// A reviewer at the origin requested changes.
    ChangesRequested,
    /// A check failed.
    FailingCheck,
    /// The target's protection wants the branch up to date with the target first.
    Behind,
    /// It was made a draft at the origin.
    Draft,
}

impl OriginWait {
    /// Whether the principal is the one it waits for: the origin does not move on by itself.
    /// `auto_merge` is whether the origin merges it by itself once nothing holds it.
    pub fn on_principal(self, auto_merge: bool) -> bool {
        match self {
            OriginWait::Origin => false,
            OriginWait::Merge => !auto_merge,
            OriginWait::Review
            | OriginWait::ChangesRequested
            | OriginWait::FailingCheck
            | OriginWait::Behind
            | OriginWait::Draft => true,
        }
    }
}

/// Work of an item that goes to the origin as a pull request of its branch, in merge mode
/// `origin`: `commit` is the reviewed commit the branch is pushed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OriginWork {
    pub item: TaskId,
    pub commit: CommitId,
}

/// What the device that holds the merge of [`OriginWork`] found at the origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtOrigin {
    /// The latest pull request of the item's branch, whatever became of it; `None` when the
    /// branch never had one.
    pub pull_request: Option<PullRequestState>,
    /// Whether the item's branch at the origin, as this device last pushed or fetched it, has the
    /// reviewed work: the commit itself, or the one it is squashed into.
    pub branch_has_work: bool,
    /// Whether the target, as the log has it, has the commit of the merged pull request.
    pub merge_in_target: bool,
}

/// What follows for an item from the pull request of its branch, in merge mode `origin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterPullRequest {
    /// It waits: the pull request is open and may merge, its merge is not in the target yet, or
    /// the work is not approved and the pull request only matters once it merges.
    Nothing,
    /// The approved work has no pull request: push the branch at the reviewed commit and open one.
    Open,
    /// The pull request is open on an earlier push, as when the work was rebased after a
    /// conflict: push the branch at the reviewed commit, and the same pull request goes on.
    Push,
    /// The pull request is open and may merge, and the policy's `auto_merge` is on, but it is
    /// not on at the origin, as when turning it on failed: turn it on.
    TurnOnAutoMerge,
    /// The origin merged it as `commit`, which the target has: write the merge and move the item
    /// to `done`. The origin decides in this mode, so approved in wf or not.
    Merged { commit: CommitId },
    /// The merge is written already: move the item to `done`.
    MoveToDone,
    /// The pull request conflicts with the target: the item goes back to `back_to`, if it is
    /// live, and the next submission rebases the branch.
    Conflicts { back_to: Option<TaskState> },
    /// Closed without merging: the principal reopens it at the origin or cancels the item. Nothing
    /// is pushed again by itself.
    Closed,
}

/// Which review rounds [`State::review_rounds`] counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rounds {
    All,
    /// Not the latest submission: a verdict on it decides as the first one on it did.
    BeforeThisSubmission,
}

/// What to do when a turn of a session has ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnOutcome {
    /// The session already ended, or its item was moved on: to review, done, cancelled or back to
    /// draft, or archived.
    Close,
    /// The item waits on a dependency or an open blocker, such as the session's own question.
    Park,
    /// Prompt again: continue, and submit, ask or release when done or stuck.
    Continue,
    /// The nudges are used up without a new commit.
    GiveUp,
    /// The machine is at fault: the session ends without using up the nudges, and the item is
    /// tried again once the machine is fine.
    MachineFault(MachineFault),
}

impl State {
    /// What is written when `session` ends. `head` is the head of the session's branch when the
    /// branch has commits of its own; a work session records it, whatever the reason it ends for,
    /// except a takeover: another device writes `LeaseExpired` and cannot know the branch.
    /// `None` for a session that does not exist or a device that is not bound.
    pub fn closing(
        &self,
        session: SessionId,
        end: &SessionEnd,
        head: Option<CommitId>,
    ) -> Option<Closing> {
        let session = self.session(session)?;
        let head = match (session.role(), end) {
            (_, SessionEnd::Interruption(Interruption::LeaseExpired)) => None,
            (SessionRole::Work, _) => head,
            (SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose, _) => {
                None
            }
        };
        let closing = |reason, actor: Actor, note: Option<String>| Closing {
            reason,
            message: None,
            note: note.map(|text| ClosingNote {
                by: actor.clone(),
                kind: CommentKind::Plain,
                text,
            }),
            actor,
            head,
        };
        Some(match end {
            SessionEnd::Finish(finish) => {
                let by_agent = session.actor();
                match finish {
                    Finish::Submit { note, message } => Closing {
                        message: message.clone().map(|text| ClosingNote {
                            by: by_agent.clone(),
                            kind: CommentKind::CommitMessage,
                            text,
                        }),
                        ..closing(EndReason::Submitted, by_agent, note.clone())
                    },
                    Finish::Release { note } => {
                        closing(EndReason::Released, by_agent, note.clone())
                    }
                    Finish::Reviewed => closing(EndReason::Reviewed, by_agent, None),
                    Finish::Supervised => closing(EndReason::Supervised, by_agent, None),
                    Finish::Diagnosed => closing(EndReason::Diagnosed, by_agent, None),
                }
            }
            SessionEnd::Interruption(interruption) => {
                let principal = self.principal_of(&session.device())?;
                let by_daemon = Actor::Daemon(principal);
                match interruption {
                    Interruption::Stop(AfterStop::Block { note })
                        if self.may_start_again(session) =>
                    {
                        let stopped = format!(
                            "{} stopped the {} session {} of {}",
                            self.principal_label(&principal),
                            session.role().name(),
                            session.id().short(),
                            session.agent().name,
                        );
                        let text = match note.as_deref().map(str::trim) {
                            None | Some("") => format!("{stopped}."),
                            Some(why) => format!("{stopped}: {why}"),
                        };
                        Closing {
                            reason: EndReason::Cancelled,
                            actor: by_daemon,
                            message: None,
                            // It mentions the principal first, so that it waits on them and not
                            // on a supervisor, who would answer it.
                            note: Some(ClosingNote {
                                by: Actor::Principal(principal),
                                kind: CommentKind::Blocker,
                                text,
                            }),
                            head,
                        }
                    }
                    Interruption::Stop(AfterStop::Block { .. } | AfterStop::Hold)
                    | Interruption::MovedOn => closing(EndReason::Cancelled, by_daemon, None),
                    Interruption::TimedOut => closing(EndReason::TimedOut, by_daemon, None),
                    Interruption::Interrupted => closing(EndReason::Interrupted, by_daemon, None),
                    Interruption::LeaseExpired => closing(EndReason::LeaseExpired, by_daemon, None),
                    Interruption::Outclaimed => closing(EndReason::Outclaimed, by_daemon, None),
                    Interruption::MachineFault(fault) => {
                        closing(EndReason::MachineFault(*fault), by_daemon, None)
                    }
                    Interruption::Failed { because } => closing(
                        EndReason::Failed,
                        by_daemon,
                        Some(format!("The session failed: {because}")),
                    ),
                    Interruption::GaveUp {
                        turns,
                        last_message,
                    } => {
                        let without = match session.role() {
                            SessionRole::Work => "a new commit",
                            SessionRole::Review { .. } => "a verdict",
                            SessionRole::Supervise => "an answer",
                            SessionRole::Diagnose => "a report",
                        };
                        let gave_up = format!("Gave up: {turns} turns in a row without {without}.");
                        let note = match last_message.trim() {
                            "" => gave_up,
                            said => format!(
                                "{gave_up} The agent last said:\n\n{}",
                                truncated(said, LAST_MESSAGE_LIMIT)
                            ),
                        };
                        closing(EndReason::Released, by_daemon, Some(note))
                    }
                }
            }
        })
    }

    /// Whether another session could start on what `session` claims once it ends, as far as the
    /// state of its item says: not on work that was moved on, such as to done or back to draft,
    /// nor on a review of an item that is in review no more, nor on the blockers of one that is done
    /// or cancelled.
    fn may_start_again(&self, session: &Session) -> bool {
        match (session.role(), self.live_state(session.task())) {
            (_, None) => false,
            (SessionRole::Work, Some(state)) => match state {
                TaskState::Open | TaskState::Active => true,
                TaskState::Draft | TaskState::Review | TaskState::Done | TaskState::Cancelled => {
                    false
                }
            },
            (SessionRole::Review { .. }, Some(state)) => state == TaskState::Review,
            (SessionRole::Supervise, Some(state)) => !state.is_terminal(),
            (SessionRole::Diagnose, Some(_)) => true,
        }
    }

    /// The open blocker that a stop left on `item` for sessions in `role`: while it is open, none
    /// starts, not even by hand. A review step is told by its name, whatever commit it is of.
    pub fn stop_blocker(&self, item: TaskId, role: &SessionRole) -> Option<CommentId> {
        let Some(TaskEntry::Live(live)) = self.task(item) else {
            return None;
        };
        let open = |id: &CommentId| {
            live.item()
                .comments()
                .get(id)
                .is_some_and(|comment| comment.kind == CommentKind::Blocker && comment.is_open())
        };
        self.sessions_of(item)
            .filter(|session| match (session.role(), role) {
                (
                    SessionRole::Review { step: stopped, .. },
                    SessionRole::Review { step: asked, .. },
                ) => stopped == *asked,
                (stopped, asked) => stopped == *asked,
            })
            .filter_map(|session| session.ended()?.because)
            .find(open)
    }

    /// Refuses a session on `item` in `role` while the blocker of a stop holds it
    /// ([`State::stop_blocker`]).
    pub fn ensure_not_stopped(&self, item: TaskId, role: &SessionRole) -> Result<(), Blocked> {
        match self.stop_blocker(item, role) {
            Some(blocker) => Err(Blocked::Stopped {
                task: item,
                role: role.clone(),
                blocker,
            }),
            None => Ok(()),
        }
    }

    /// Where `item` goes when its reviewed work cannot be merged: back to `open` for a conflict,
    /// which the next session resolves as it submits, and otherwise to `review`, where the
    /// dispatcher tries again. `None` when the item is not live.
    pub fn after_failed_merge(&self, item: TaskId, failure: MergeFailure) -> Option<TaskState> {
        match failure {
            MergeFailure::Conflict => self.state_if_live(item, TaskState::Open),
            MergeFailure::Transient => self.state_if_live(item, TaskState::Review),
        }
    }

    /// The work whose pull request the merge task follows in merge mode `origin`: what waits to
    /// merge, and the work of items that were claimed for a merge before, at the commit last
    /// claimed, since a pull request of theirs may still merge at the origin. Only items that are
    /// open, active or in review; none in merge mode `local`.
    pub fn work_at_origin(&self) -> Vec<OriginWork> {
        let Some(policy) = self.policy().map(|document| &document.policy) else {
            return Vec::new();
        };
        match policy.merge.mode {
            MergeMode::Origin { .. } => {}
            MergeMode::Local => return Vec::new(),
        }
        let mut work: Vec<OriginWork> = self
            .pending_merges()
            .into_iter()
            .map(|pending| OriginWork {
                item: pending.item,
                commit: pending.commit,
            })
            .collect();
        let pending: BTreeSet<TaskId> = work.iter().map(|work| work.item).collect();
        for live in self.live_tasks() {
            let followed = match live.state() {
                TaskState::Open | TaskState::Active | TaskState::Review => true,
                TaskState::Draft | TaskState::Done | TaskState::Cancelled => false,
            };
            if !followed || pending.contains(&live.id()) {
                continue;
            }
            if let Some(claim) = live.merge_claims().max_by_key(|claim| claim.stamp) {
                work.push(OriginWork {
                    item: live.id(),
                    commit: claim.commit,
                });
            }
        }
        work
    }

    /// What follows for `work` from what its device found at the origin. Only approved work that
    /// waits to merge is pushed, opened, sent back or held for the principal; a merge at the
    /// origin finishes any item.
    pub fn after_pull_request(&self, work: OriginWork, found: &AtOrigin) -> AfterPullRequest {
        let Some(TaskEntry::Live(live)) = self.task(work.item) else {
            return AfterPullRequest::Nothing;
        };
        match MergePlan::of(live, work.commit) {
            MergePlan::Nothing => return AfterPullRequest::Nothing,
            MergePlan::MoveToDone => return AfterPullRequest::MoveToDone,
            MergePlan::Merge => {}
        }
        let pending = self.pending_merges().contains(&PendingMerge {
            item: work.item,
            commit: work.commit,
        });
        match (&found.pull_request, pending) {
            (Some(PullRequestState::Merged { commit }), _) if found.merge_in_target => {
                AfterPullRequest::Merged { commit: *commit }
            }
            (Some(PullRequestState::Merged { .. }), _) | (_, false) => AfterPullRequest::Nothing,
            (None, true) => AfterPullRequest::Open,
            (Some(PullRequestState::Closed), true) => AfterPullRequest::Closed,
            (Some(PullRequestState::Open { .. }), true) if !found.branch_has_work => {
                AfterPullRequest::Push
            }
            (
                Some(PullRequestState::Open {
                    mergeable,
                    auto_merge,
                    ..
                }),
                true,
            ) => match mergeable {
                Mergeable::Conflicting => AfterPullRequest::Conflicts {
                    back_to: self.after_failed_merge(work.item, MergeFailure::Conflict),
                },
                Mergeable::Yes | Mergeable::Unknown if !auto_merge && self.wants_auto_merge() => {
                    AfterPullRequest::TurnOnAutoMerge
                }
                Mergeable::Yes | Mergeable::Unknown => AfterPullRequest::Nothing,
            },
        }
    }

    /// Whether the policy has wf turn on the origin's auto-merge for its pull requests.
    fn wants_auto_merge(&self) -> bool {
        self.policy()
            .is_some_and(|document| match document.policy.merge.mode {
                MergeMode::Origin { auto_merge, .. } => auto_merge,
                MergeMode::Local => false,
            })
    }

    /// What follows when checks fail on the merge result of `item` by its own fault: back to work,
    /// unless [`State::failed_check_runs`] reached the limit or the item is not live.
    pub fn after_failed_checks(&self, item: TaskId) -> AfterFailedChecks {
        let runs = self.failed_check_runs(item);
        match self.state_if_live(item, TaskState::Open) {
            Some(open) if runs < FAILED_CHECK_RUNS_LIMIT => {
                AfterFailedChecks::BackToWork { to: open }
            }
            Some(_) | None => AfterFailedChecks::WaitsForPrincipal { runs },
        }
    }

    /// Where a request for changes by `by` on the submitted work of `item` sends it, by the
    /// review rounds the item had before this submission. Once a request waits for the principal,
    /// those of the other steps on the submission wait too: only the principal's verdict, a move or
    /// a cancel ends the hold, not a comment that starts the count over. The verdict records the
    /// answer, so the fold does not depend on the policy.
    pub fn after_changes_requested(&self, item: TaskId, by: &Actor) -> AfterChangesRequested {
        if let (Actor::Agent { .. }, Some(ReviewStatus::RoundLimitReached { rounds })) =
            (by, self.review_status(item))
        {
            return AfterChangesRequested::WaitsForPrincipal { rounds };
        }
        let max_rounds = self.policy().and_then(|document| {
            let policy = &document.policy;
            let Some(TaskEntry::Live(live)) = self.task(item) else {
                return None;
            };
            policy
                .review_level(live.effective_review_level(policy))?
                .max_rounds
        });
        match (by, max_rounds) {
            (Actor::Agent { .. }, Some(max_rounds)) => {
                let rounds = self.review_rounds(item, Rounds::BeforeThisSubmission);
                if rounds >= max_rounds.get() {
                    AfterChangesRequested::WaitsForPrincipal { rounds }
                } else {
                    AfterChangesRequested::BackToWork
                }
            }
            (Actor::Agent { .. }, None) | (Actor::Principal(_) | Actor::Daemon(_), _) => {
                AfterChangesRequested::BackToWork
            }
        }
    }

    /// What a verdict by `by` on the submitted work of `item` records as its
    /// [`Reviewed::round_limit_reached`](crate::event::Reviewed::round_limit_reached).
    pub fn round_limit_reached(&self, item: TaskId, verdict: Verdict, by: &Actor) -> Option<u32> {
        match verdict {
            Verdict::RequestChanges => match self.after_changes_requested(item, by) {
                AfterChangesRequested::BackToWork => None,
                AfterChangesRequested::WaitsForPrincipal { rounds } => Some(rounds),
            },
            Verdict::Approve | Verdict::Escalate => None,
        }
    }

    /// The change requests that a verdict by `by` on the submitted work of `item` overrules, for
    /// its writer to resolve: when the principal approves at the round limit, the agents' open
    /// ones, oldest first. Left open, they would keep the next work session from submitting if
    /// the merge sent the work back.
    pub fn overruled_change_requests(
        &self,
        item: TaskId,
        verdict: Verdict,
        by: &Actor,
    ) -> Vec<CommentId> {
        let at_round_limit = matches!(
            self.review_status(item),
            Some(ReviewStatus::RoundLimitReached { .. })
        );
        let Some(TaskEntry::Live(live)) = self.task(item) else {
            return Vec::new();
        };
        match (verdict, by) {
            (Verdict::Approve, Actor::Principal(_)) if at_round_limit => {
                let mut open: Vec<_> = live
                    .item()
                    .comments()
                    .iter()
                    .filter(|(_, comment)| {
                        comment.kind.is_change_request()
                            && comment.is_open()
                            && matches!(comment.by, Actor::Agent { .. })
                    })
                    .map(|(id, comment)| (comment.at, *id))
                    .collect();
                open.sort();
                open.into_iter().map(|(_, id)| id).collect()
            }
            (Verdict::Approve | Verdict::RequestChanges | Verdict::Escalate, _) => Vec::new(),
        }
    }

    /// The review rounds of `item` since the principal last acted on it: its submissions that an
    /// agent's review sent back with a request for changes. Several steps that request changes on
    /// one submission make one round; a request that waits for the principal makes none, nor do
    /// those of the principal and of the daemon.
    pub fn review_rounds(&self, item: TaskId, which: Rounds) -> u32 {
        let Some(TaskEntry::Live(live)) = self.task(item) else {
            return 0;
        };
        let mut submitted: Vec<Hlc> = self
            .sessions_of(item)
            .filter(|session| session.role() == SessionRole::Work)
            .filter_map(|session| {
                let ended = session.ended()?;
                match ended.reason.outcome() {
                    Outcome::Submitted => Some(ended.at()),
                    Outcome::Finished | Outcome::Failed | Outcome::Neither => None,
                }
            })
            .collect();
        submitted.sort();
        let since = live.item().principal_touched();
        let sent_back: BTreeSet<usize> = self
            .standing_verdicts(live)
            .filter(|review| {
                review.verdict == Verdict::RequestChanges
                    && review.round_limit_reached.is_none()
                    && matches!(review.by, Actor::Agent { .. })
                    && since.is_none_or(|since| review.stamp.hlc > since)
            })
            // The submissions before the verdict: the last of them is the one it reviewed.
            .map(|review| submitted.partition_point(|at| *at < review.stamp.hlc))
            .filter(|before| match which {
                Rounds::All => true,
                Rounds::BeforeThisSubmission => *before < submitted.len(),
            })
            .collect();
        u32::try_from(sent_back.len()).unwrap_or(u32::MAX)
    }

    /// How many check runs on the merge result of `item` failed since the principal last acted on
    /// it, at its submission or at its merge. The daemon tells a failed run as one check failure
    /// naming every check that failed.
    pub fn failed_check_runs(&self, item: TaskId) -> usize {
        let Some(TaskEntry::Live(live)) = self.task(item) else {
            return 0;
        };
        let since = live.item().principal_touched();
        live.item()
            .comments()
            .values()
            .filter(|comment| {
                comment.kind == CommentKind::CheckFailure
                    && since.is_none_or(|since| comment.at > since)
            })
            .count()
    }

    /// The state the daemon moves the item of a work session to when the session starts:
    /// `active`, if the item is live. `None` for a session that has ended meanwhile: its end left
    /// the item where it was, and nothing would move it back.
    pub fn start_move(&self, session: SessionId) -> Option<(TaskId, TaskState)> {
        let session = self.session(session)?;
        if session.role() != SessionRole::Work || !session.is_live() {
            return None;
        }
        let active = self.state_if_live(session.task(), TaskState::Active)?;
        Some((session.task(), active))
    }

    /// Whether the item's branch is rebased onto the target as `session` submits (by `wf work
    /// submit`, in the agent's repository), before anything is written: for work on an item that is being worked on. Nobody has approved its
    /// commits yet, so rewriting them costs nothing, and the reviewer sees them as they will land.
    /// Approved work, which waits in review for its merge, is never rewritten.
    pub fn rebases_at_submit(&self, session: SessionId) -> bool {
        let Some(session) = self.session(session) else {
            return false;
        };
        let working = match session.role() {
            SessionRole::Work => true,
            SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose => false,
        };
        let at_work = match self.live_state(session.task()) {
            Some(TaskState::Open | TaskState::Active) => true,
            Some(TaskState::Review | TaskState::Done | TaskState::Cancelled | TaskState::Draft)
            | None => false,
        };
        working && at_work
    }

    /// What happens to the item of `session` when it ends for `reason`. The daemon does it before
    /// it writes the end, while the session still holds the item, so the item is never ready in
    /// between. `head` is the one the end names. `None` for a session that does not exist.
    pub fn after_end(
        &self,
        session: SessionId,
        reason: EndReason,
        head: Option<CommitId>,
    ) -> Option<AfterEnd> {
        let session = self.session(session)?;
        if session.role() != SessionRole::Work {
            return Some(AfterEnd::Nothing);
        }
        let item = session.task();
        let used = |state| self.state_if_live(item, state);
        let move_to = |state: Option<TaskState>| state.map_or(AfterEnd::Nothing, AfterEnd::MoveTo);
        Some(match reason {
            EndReason::Submitted => match (self.needs_review(item), head) {
                (true, _) => move_to(used(TaskState::Review)),
                (false, Some(commit)) => match used(TaskState::Done) {
                    Some(_) => AfterEnd::MergeThenDone {
                        commit,
                        wait_in: self.after_failed_merge(item, MergeFailure::Transient),
                    },
                    None => AfterEnd::Nothing,
                },
                (false, None) => move_to(used(TaskState::Done)),
            },
            EndReason::Reviewed | EndReason::Supervised | EndReason::Diagnosed => AfterEnd::Nothing,
            EndReason::Released
            | EndReason::TimedOut
            | EndReason::Failed
            | EndReason::Cancelled
            | EndReason::Interrupted
            | EndReason::MachineFault(_)
            | EndReason::LeaseExpired
            | EndReason::Outclaimed
            | EndReason::DeviceRemoved => {
                let held_by_another = self
                    .holder(item, &SessionRole::Work)
                    .is_some_and(|holder| holder.id() != session.id());
                // Only an item that is being worked on goes back: one that was moved on, to done
                // or to review, stays where it is.
                if held_by_another || self.live_state(item) != Some(TaskState::Active) {
                    AfterEnd::Nothing
                } else {
                    move_to(used(TaskState::Open))
                }
            }
        })
    }

    /// What to do after a turn. `nudges_used` counts the turns in a row that ended without a new
    /// commit on the branch, this one included. `machine_fault` is what is wrong with the machine
    /// the session runs on, if anything: a turn on a machine at fault says nothing about the work.
    pub fn turn_outcome(
        &self,
        session: SessionId,
        nudges_used: u32,
        nudges_allowed: u32,
        machine_fault: Option<MachineFault>,
    ) -> TurnOutcome {
        let Some(folded) = self.session(session).filter(|session| session.is_live()) else {
            return TurnOutcome::Close;
        };
        let item = folded.task();
        // Only work waits: the other roles act on an item that waits for them.
        let working = match folded.role() {
            SessionRole::Work => true,
            SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose => false,
        };
        let moved_on = match self.live_state(item) {
            Some(TaskState::Open | TaskState::Active) => false,
            Some(TaskState::Review | TaskState::Done | TaskState::Cancelled | TaskState::Draft)
            | None => true,
        };
        if working && moved_on {
            return TurnOutcome::Close;
        }
        // A review of a commit that new work replaced has no verdict left to give.
        if let SessionRole::Review { commit, .. } = folded.role()
            && self
                .submission(item)
                .is_none_or(|(submitted, _)| submitted != commit)
        {
            return TurnOutcome::Close;
        }
        if let Some(fault) = machine_fault {
            return TurnOutcome::MachineFault(fault);
        }
        if self.session_waits(session, &self.dependency_graph()) {
            return TurnOutcome::Park;
        }
        if nudges_used > nudges_allowed {
            TurnOutcome::GiveUp
        } else {
            TurnOutcome::Continue
        }
    }

    /// What a parked session does next: as after a turn ([`State::turn_outcome`]), except that it
    /// stays parked while a hold on the workforce or on its device stands, or its task's bundle
    /// holds it, which wakes nothing.
    pub fn parked_outcome(
        &self,
        session: SessionId,
        nudges_allowed: u32,
        machine_fault: Option<MachineFault>,
    ) -> TurnOutcome {
        let outcome = self.turn_outcome(session, 0, nudges_allowed, machine_fault);
        let held = self.session(session).is_some_and(|folded| {
            self.held_on(folded.device())
                || self
                    .task_including_archived(folded.task())
                    .is_some_and(|task| self.held_by_bundle(task).is_some())
        });
        match outcome {
            TurnOutcome::Continue | TurnOutcome::GiveUp if held => TurnOutcome::Park,
            TurnOutcome::Close
            | TurnOutcome::Park
            | TurnOutcome::Continue
            | TurnOutcome::GiveUp
            | TurnOutcome::MachineFault(_) => outcome,
        }
    }

    /// Whether `session` is a live work session whose item waits on a dependency or on an open
    /// blocker, such as the session's own question. The runner parks such a session after its
    /// turn, and the dashboards show it as parked. `graph` is the dependency graph of this state,
    /// which callers asking about many sessions build once.
    pub fn session_waits(&self, session: SessionId, graph: &DependencyGraph) -> bool {
        self.live_work_of(session).is_some_and(|item| {
            self.waits_on_blocker(session) || !self.unfinished_dependencies(graph, item).is_empty()
        })
    }

    /// Whether `session` is a live work session whose item is held up by a blocker, so that it
    /// parks after its turn until the blocker is resolved. Sessions in other roles act on an item all the same.
    pub fn waits_on_blocker(&self, session: SessionId) -> bool {
        self.live_work_of(session)
            .is_some_and(|item| match self.task(item) {
                Some(TaskEntry::Live(live)) => live.is_held_up(),
                Some(TaskEntry::Archived(_)) | None => false,
            })
    }

    /// The open blockers for which a submission of `session` is refused, oldest first: those the
    /// daemon did not write. It writes one when a check fails for another reason than the work,
    /// which the merge waits for and the review does not, or when the checks failed too often, and
    /// then the submission is checked again anyway.
    pub fn blockers_of_submission(&self, session: SessionId) -> Vec<CommentId> {
        let Some(TaskEntry::Live(live)) =
            self.live_work_of(session).and_then(|item| self.task(item))
        else {
            return Vec::new();
        };
        live.item()
            .open_comments()
            .into_iter()
            .filter(|(_, comment)| {
                comment.kind == CommentKind::Blocker && !matches!(comment.by, Actor::Daemon(_))
            })
            .map(|(id, _)| id)
            .collect()
    }

    /// The item `session` works on, when it is a live work session.
    fn live_work_of(&self, session: SessionId) -> Option<TaskId> {
        self.session(session)
            .filter(|folded| folded.is_live() && folded.role() == SessionRole::Work)
            .map(|folded| folded.task())
    }

    /// What `session` is told first after a restart of the daemon, which last prompted it at
    /// `prompted_ms`, in milliseconds since the epoch.
    pub fn resume_after_restart(&self, session: SessionId, prompted_ms: u64) -> Resume {
        let Some(folded) = self.session(session) else {
            return Resume::AfterRestart;
        };
        let asked = match self.task(folded.task()) {
            Some(TaskEntry::Live(item)) => item.item().comments().values().any(|comment| {
                comment.session() == Some(session)
                    && comment.kind == CommentKind::Blocker
                    && comment.at.wall_ms() >= prompted_ms
            }),
            Some(TaskEntry::Archived(_)) | None => false,
        };
        if asked {
            Resume::AfterWait
        } else {
            Resume::AfterRestart
        }
    }

    /// The state of a live item; `None` for an archived one.
    pub fn live_state(&self, item: TaskId) -> Option<TaskState> {
        match self.task(item)? {
            TaskEntry::Live(item) => Some(item.state()),
            TaskEntry::Archived(_) => None,
        }
    }

    /// `state`, when `item` is live: what the daemon moves an archived or unknown item to is
    /// nothing.
    pub(crate) fn state_if_live(&self, item: TaskId, state: TaskState) -> Option<TaskState> {
        self.live_state(item).map(|_| state)
    }

    fn needs_review(&self, item: TaskId) -> bool {
        let Some(policy) = self.policy().map(|document| &document.policy) else {
            return false;
        };
        match self.task(item) {
            Some(TaskEntry::Live(item)) => item.needs_review(policy),
            Some(TaskEntry::Archived(_)) | None => false,
        }
    }
}

/// At most `limit` characters of `text`, cut at a character boundary.
fn truncated(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
