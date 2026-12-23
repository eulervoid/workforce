//! The checks of the policy at submission: the daemon runs them on the merge of the work into the
//! target of its item, in the sandbox of agents, while the session waits, and the work is reviewed only when
//! they pass.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio::task::AbortHandle;
use wf_core::event::{CheckStage, CommentKind, Commented, EventBody};
use wf_core::id::{CommentId, HashId, SessionId, TaskId, WorkforceId};
use wf_core::identity::Actor;
use wf_core::lifecycle::{AfterFailedChecks, Finish};
use wf_core::policy::CheckConfig;
use wf_core::session::CommitId;
use wf_core::told::Told;
use wf_vcs::{GitCli, MergeTree};

use super::check::{Blame, FailedCheck, told_all};
use super::{SessionError, blocking};
use crate::proto::EndAnswer;
use crate::{Daemon, Loaded};

/// How often the checks of a submission run at most while each run fails for a full disk: the work
/// itself may be what fills it, which its agent is to hear of.
const RUNS_ON_A_FULL_DISK: usize = 3;

/// Where the checks of a submission are, per session.
#[derive(Default)]
pub(crate) struct SubmissionChecks {
    sessions: Mutex<BTreeMap<SessionId, Checks>>,
    changed: Notify,
}

enum Checks {
    /// Running on the merge of `commit`.
    Running { commit: CommitId, task: AbortHandle },
    /// Passed on the merge of `commit`: the session ends with it as `finish` says, once its task
    /// found nothing untold for it.
    Passed { commit: CommitId, finish: Finish },
    /// Passed on the merge of `commit`, and the session went on, as it was told what was written
    /// meanwhile: submitting `commit` again runs no check.
    Checked { commit: CommitId },
    /// Failed by the work's fault: the next prompt of the session, which has not been given yet.
    Failed(ChecksFailed),
}

/// What the session is told of checks that failed by its work.
pub(super) struct ChecksFailed {
    /// Which checks failed and how, and what to do.
    pub(super) prompt: String,
    /// The change request on the item that says the same, which the prompt tells; `None` when
    /// the checks could not run, which the item does not hear of.
    pub(super) comment: Option<CommentId>,
}

impl SubmissionChecks {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, Checks>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts the checks of `session` with `spawn`, which stops the ones running.
    fn begin(
        &self,
        session: SessionId,
        commit: CommitId,
        spawn: impl FnOnce() -> tokio::task::JoinHandle<()>,
    ) {
        let mut sessions = self.lock();
        if let Some(Checks::Running { task, .. }) = sessions.remove(&session) {
            task.abort();
        }
        // Spawned with the lock held, so that the task cannot settle before it is entered.
        let task = spawn().abort_handle();
        sessions.insert(session, Checks::Running { commit, task });
    }

    /// Whether the checks of `session` run now.
    fn is_running(&self, session: SessionId) -> bool {
        matches!(self.lock().get(&session), Some(Checks::Running { .. }))
    }

    /// Whether what the checks of `session` come to is still to be acted on once its turn is over.
    /// Until then the session ends with the commit it submitted or is prompted with what failed,
    /// and what is written for it meanwhile is told there: told during the turn, it would count
    /// as known to a submission made before it.
    pub(super) fn is_open(&self, session: SessionId) -> bool {
        match self.lock().get(&session) {
            Some(Checks::Running { .. } | Checks::Passed { .. } | Checks::Failed(_)) => true,
            Some(Checks::Checked { .. }) | None => false,
        }
    }

    /// The commit whose checks of `session` passed, which the session is to end with.
    pub(super) fn passed(&self, session: SessionId) -> Option<CommitId> {
        match self.lock().get(&session) {
            Some(Checks::Passed { commit, .. }) => Some(*commit),
            Some(Checks::Running { .. } | Checks::Checked { .. } | Checks::Failed { .. })
            | None => None,
        }
    }

    /// Whether the checks of `session` passed on the merge of `commit`.
    fn passed_on(&self, session: SessionId, commit: CommitId) -> bool {
        match self.lock().get(&session) {
            Some(Checks::Passed { commit: passed, .. } | Checks::Checked { commit: passed }) => {
                *passed == commit
            }
            Some(Checks::Running { .. } | Checks::Failed { .. }) | None => false,
        }
    }

    /// How the session ends, now that its checks passed.
    pub(super) fn passed_finish(&self, session: SessionId) -> Option<Finish> {
        match self.lock().get(&session) {
            Some(Checks::Passed { finish, .. }) => Some(finish.clone()),
            Some(Checks::Running { .. } | Checks::Checked { .. } | Checks::Failed { .. })
            | None => None,
        }
    }

    /// The session goes on after its checks passed, as it is told what was written meanwhile:
    /// it ends when it submits again, and a submission of the same commit runs no check.
    pub(super) fn went_on(&self, session: SessionId) {
        let mut sessions = self.lock();
        if let Some(Checks::Passed { commit, .. }) = sessions.get(&session) {
            let commit = *commit;
            sessions.insert(session, Checks::Checked { commit });
        }
    }

    /// What the checks of the `commit` of `session` came to, unless they were stopped or replaced
    /// meanwhile.
    fn settle(&self, session: SessionId, commit: CommitId, settled: Option<Checks>) {
        let mut sessions = self.lock();
        let pending = matches!(
            sessions.get(&session),
            Some(Checks::Running { commit: pending, .. }) if *pending == commit
        );
        if pending {
            match settled {
                Some(settled) => sessions.insert(session, settled),
                None => sessions.remove(&session),
            };
        }
        drop(sessions);
        self.changed.notify_waiters();
    }

    /// Completes once the checks of the session do not run any more.
    pub(super) async fn until_settled(&self, session: SessionId) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.is_running(session) {
                return;
            }
            changed.await;
        }
    }

    /// The prompt that tells `session` which checks failed, once.
    pub(super) fn take_failure(&self, session: SessionId) -> Option<ChecksFailed> {
        let mut sessions = self.lock();
        match sessions.remove(&session) {
            Some(Checks::Failed(failed)) => Some(failed),
            Some(other) => {
                sessions.insert(session, other);
                None
            }
            None => None,
        }
    }

    /// Forgets the checks of `session`, stopping those that run.
    pub(super) fn clear(&self, session: SessionId) {
        if let Some(Checks::Running { task, .. }) = self.lock().remove(&session) {
            task.abort();
        }
        self.changed.notify_waiters();
    }
}

/// What a submission is checked on.
pub(super) struct Submission {
    pub workforce: WorkforceId,
    pub session: SessionId,
    pub item: TaskId,
    pub commit: CommitId,
    /// How the session ends once the checks pass.
    pub finish: Finish,
}

impl Daemon {
    /// Whether the submission of `commit` by `session` has been checked: its checks passed.
    pub(super) fn submission_checked(&self, session: SessionId, commit: CommitId) -> bool {
        self.submissions.passed_on(session, commit)
    }

    /// The checks of the policy to run on the merge at submission, in either merge mode; none
    /// when the policy has none.
    pub(super) fn checks_of(
        state: &wf_core::state::State,
    ) -> Result<Vec<CheckConfig>, SessionError> {
        let policy = &state.policy().ok_or(SessionError::NoPolicy)?.policy;
        Ok(policy.merge.checks.clone())
    }

    /// Starts the checks of a submission in the background, and answers that they run. The session
    /// goes on until they are done: the agent's next prompt tells what failed, and when they pass
    /// the task of the session ends it as the agent said, unless something was written for it
    /// meanwhile.
    pub(super) fn begin_submission_checks(
        self: &Arc<Self>,
        loaded: &Arc<Loaded>,
        submission: Submission,
        checks: Vec<CheckConfig>,
    ) -> Result<EndAnswer, SessionError> {
        if self.submissions.is_running(submission.session) {
            return Err(SessionError::ChecksRunning);
        }
        let names = checks.iter().map(|check| check.name.clone()).collect();
        let (daemon, loaded) = (Arc::clone(self), Arc::clone(loaded));
        let (session, commit) = (submission.session, submission.commit);
        self.submissions.begin(session, commit, move || {
            crate::spawn(async move {
                let settled = match daemon
                    .check_submission_with_space(&loaded, &submission, &checks)
                    .await
                {
                    Ok(settled) => settled,
                    // Nothing to tell: the session is told it restarted when the daemon resumes it.
                    Err(SessionError::Halted) => None,
                    Err(error) => {
                        tracing::warn!(
                            "could not check the submission of session {}: {}",
                            submission.session.short(),
                            crate::explain(&error)
                        );
                        Some(Checks::Failed(ChecksFailed {
                            prompt: format!(
                                "Your submission was not sent to review: the checks could not \
                                 run: {}\nSubmit again to try again, or release the item with \
                                 `wf work release --note \"<why>\"`.",
                                crate::explain(&error)
                            ),
                            comment: None,
                        }))
                    }
                };
                daemon
                    .submissions
                    .settle(submission.session, submission.commit, settled);
            })
        });
        Ok(EndAnswer::Checking { checks: names })
    }

    /// Checks the submission, again once there is space when the disk was full, up to
    /// [`RUNS_ON_A_FULL_DISK`] times. The session waits meanwhile, as while its checks run.
    async fn check_submission_with_space(
        self: &Arc<Self>,
        loaded: &Arc<Loaded>,
        submission: &Submission,
        checks: &[CheckConfig],
    ) -> Result<Option<Checks>, SessionError> {
        let mut runs = 1;
        loop {
            let error = match self.check_submission(loaded, submission, checks).await {
                Ok(settled) => return Ok(settled),
                Err(error) => error,
            };
            let disk_full = matches!(error, SessionError::DiskFullDuringCheck(_))
                || self.faults.note_space("what a check needs", &error);
            if !disk_full || runs == RUNS_ON_A_FULL_DISK {
                return Err(error);
            }
            runs += 1;
            tracing::info!(
                "the submission of session {} is checked again once there is space: {}",
                submission.session.short(),
                crate::explain(&error)
            );
            tokio::select! {
                biased;
                () = self.until_halted() => return Err(SessionError::Halted),
                () = self.faults.until_space() => {}
            }
        }
    }

    /// Runs `checks` on the merge of the submitted work and tells what follows from it: `None` when
    /// nothing is left to tell the session.
    async fn check_submission(
        self: &Arc<Self>,
        loaded: &Arc<Loaded>,
        submission: &Submission,
        checks: &[CheckConfig],
    ) -> Result<Option<Checks>, SessionError> {
        let Submission {
            workforce,
            session,
            item,
            commit,
            ..
        } = *submission;
        let (target, chain) = self
            .read(loaded, move |state| {
                let target = state.target_of_id(item)?;
                Some((target.to_string(), state.chain_commits(target)))
            })
            .await?
            .ok_or(SessionError::UnknownItem(item))?;
        let repository = self.bare_repository(workforce);
        let made = {
            let (repository, target) = (repository.clone(), target.clone());
            blocking(move || GitCli::open(&repository)?.merge_tree(&target, commit, &chain))
                .await??
        };
        let failed = match made {
            MergeTree::Clean { base, tree, .. } => {
                self.check_merge(
                    workforce,
                    loaded,
                    item,
                    &repository,
                    checks,
                    base,
                    tree,
                    CheckStage::Submission { session },
                    |_| {},
                )
                .await?
            }
            // Nothing is left to merge, or the merge cannot be made: the merge tells.
            MergeTree::Landed { .. } | MergeTree::Conflict { .. } | MergeTree::Rewritten => {
                Vec::new()
            }
        };
        let (by_work, not_by_work): (Vec<_>, Vec<_>) = failed
            .into_iter()
            .partition(|failed| failed.blame == Blame::Work);
        if by_work.is_empty() {
            self.submission_passed(loaded, submission, &target, &not_by_work)
                .await?;
            return Ok(Some(Checks::Passed {
                commit,
                finish: submission.finish.clone(),
            }));
        }
        self.submission_failed(loaded, submission, &target, &by_work, &not_by_work)
            .await
    }

    /// Tells the principal of the checks that failed for another reason than the work, and leaves
    /// the session to its task to end, now that the checks passed.
    async fn submission_passed(
        self: &Arc<Self>,
        loaded: &Arc<Loaded>,
        submission: &Submission,
        target: &str,
        not_by_work: &[FailedCheck],
    ) -> Result<(), SessionError> {
        // Before the session ends, so that the item goes to review with the blocker open, and
        // the merge waits for the principal. The blockers are for the principal, not the session:
        // they count as told to it.
        if !not_by_work.is_empty() {
            let state = self.snapshot(loaded).await?;
            let principal = self.principal_of_device(&state)?;
            let mut blockers = Told::default();
            for failed in not_by_work {
                let text = failed.told(target);
                let blocker = self
                    .comment_to_principal(
                        loaded,
                        &state,
                        principal,
                        submission.item,
                        CommentKind::Blocker,
                        text,
                    )
                    .await?;
                blockers.comments.insert(blocker);
            }
            self.records.tell_now(submission.session, blockers)?;
        }
        Ok(())
    }

    /// Tells the agent of the checks that failed by the work, as a change request, unless they
    /// failed too often since the principal last acted: then the principal is told and the session
    /// waits for them. What failed for another reason is told to the principal.
    async fn submission_failed(
        &self,
        loaded: &Loaded,
        submission: &Submission,
        target: &str,
        by_work: &[FailedCheck],
        not_by_work: &[FailedCheck],
    ) -> Result<Option<Checks>, SessionError> {
        let item = submission.item;
        // The checks took a while: the principal may have acted on the item meanwhile.
        let state = self.snapshot(loaded).await?;
        let principal = self.principal_of_device(&state)?;
        if !not_by_work.is_empty() {
            let text = format!(
                "Not sent back for these, which are not the work's fault:\n\n{}",
                told_all(not_by_work, target)
            );
            self.comment_to_principal(loaded, &state, principal, item, CommentKind::Plain, text)
                .await?;
        }
        match state.after_failed_checks(item) {
            AfterFailedChecks::BackToWork { .. } => {
                let failures = told_all(by_work, target);
                let written = self
                    .author(
                        loaded,
                        Actor::Daemon(principal),
                        EventBody::Commented(Commented {
                            kind: CommentKind::CheckFailure,
                            ..Commented::plain(item.into(), failures.clone())
                        }),
                    )
                    .await?;
                let comment = CommentId::from(written.id());
                Ok(Some(Checks::Failed(ChecksFailed {
                    prompt: wf_core::brief::checks_failed_nudge(item, &comment.short(), &failures),
                    comment: Some(comment),
                })))
            }
            AfterFailedChecks::WaitsForPrincipal { runs } => {
                let text = format!(
                    "The checks failed on the merge into {target} again, after {runs} failed runs \
                     since you last acted on the item, so the work is not sent back by itself. \
                     Resolve this to check it again and send it back with what fails.\n\n{}",
                    told_all(by_work.iter().chain(not_by_work), target)
                );
                self.comment_to_principal(
                    loaded,
                    &state,
                    principal,
                    item,
                    CommentKind::Blocker,
                    text,
                )
                .await?;
                // The blocker parks the session; there is nothing to prompt it with.
                Ok(None)
            }
        }
    }
}
