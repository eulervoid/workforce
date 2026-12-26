//! Ending sessions: what is written when one ends, and what follows for its item.

use std::sync::Arc;

use wf_core::claims::Presence;
use wf_core::event::{Commented, EventBody, SessionEnded, TaskMoved};
use wf_core::history::SubmitMessage;
use wf_core::hlc::Hlc;
use wf_core::id::{CommentId, EventId, HashId, ItemId, SessionId, TaskId, WorkforceId};
use wf_core::identity::Actor;
use wf_core::item::{TaskEntry, TaskState};
use wf_core::lifecycle::{AfterEnd, Closing, ClosingNote, Finish, Interruption, SessionEnd};
use wf_core::policy::{AttributionConfig, TaskReferenceConfig};
use wf_core::session::{CommitId, SessionRole};
use wf_core::state::State;
use wf_scrub::ScrubCounts;
use wf_vcs::{GitCli, Import, ImportMode, VcsError, task_branch, task_repository};

use super::merge::{Attempt, MergeRequest, Reservation};
use super::snapshots::SnapshotPoint;
use super::submit::Submission;
use super::{SessionError, Stop, blocking};
use crate::proto::EndAnswer;
use crate::{Daemon, Loaded};

impl Daemon {
    pub(super) async fn move_task(
        &self,
        loaded: &Loaded,
        principal: wf_core::identity::PrincipalKey,
        item: TaskId,
        to: TaskState,
        because: Option<CommentId>,
        by_session: Option<SessionId>,
    ) -> Result<(), SessionError> {
        self.author(
            loaded,
            Actor::Daemon(principal),
            EventBody::TaskMoved(TaskMoved {
                task: item,
                to,
                by_session,
                because,
            }),
        )
        .await?;
        Ok(())
    }

    /// Moves `item` to `to` for the session that is ending, unless it is there already.
    #[allow(clippy::too_many_arguments)]
    async fn move_task_once(
        &self,
        loaded: &Loaded,
        state: &State,
        principal: wf_core::identity::PrincipalKey,
        item: TaskId,
        to: TaskState,
        because: Option<CommentId>,
        session: SessionId,
    ) -> Result<(), SessionError> {
        if state.live_state(item) == Some(to) {
            return Ok(());
        }
        self.move_task(loaded, principal, item, to, because, Some(session))
            .await
    }

    /// The comment on `item` that an earlier try of the end wrote for `note`, if one did, after
    /// `since`, when the session started. A comment by the daemon or the principal carries no
    /// session, so only the time keeps one of an earlier session with the same text from counting.
    async fn written_note(
        &self,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
        since: Hlc,
        note: &ClosingNote,
    ) -> Result<Option<CommentId>, SessionError> {
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            return Ok(None);
        };
        let candidates: Vec<CommentId> = live
            .item()
            .comments()
            .iter()
            .filter(|(_, comment)| {
                comment.by == note.by && comment.kind == note.kind && comment.at > since
            })
            .map(|(id, _)| *id)
            .collect();
        let note = note.text.clone();
        let found = loaded
            .storage
            .with(move |replica| {
                candidates.into_iter().find(|id| {
                    let event = wf_store::EventStore::event(replica.store(), &EventId::from(*id));
                    matches!(
                        event,
                        Ok(Some(event))
                            if matches!(&event.content.body, EventBody::Commented(written) if written.text == note)
                    )
                })
            })
            .await?;
        Ok(found)
    }

    /// Writes `note` on the item of `session`, which ends. A retry after a failed write finds what
    /// an earlier try wrote and goes on from there.
    async fn write_closing_note(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        state: &State,
        session: SessionId,
        mut note: ClosingNote,
    ) -> Result<CommentId, SessionError> {
        let folded = state
            .session(session)
            .ok_or(SessionError::UnknownSession(session))?;
        let item = folded.task();
        // As it is in the log if an earlier try wrote it.
        let scrubbed = self.scrub_note(loaded, &mut note).await;
        if let Some(written) = self
            .written_note(loaded, state, item, folded.started().hlc, &note)
            .await?
        {
            return Ok(written);
        }
        let written = self
            .author(
                loaded,
                note.by,
                EventBody::Commented(Commented {
                    kind: note.kind,
                    ..Commented::plain(item.into(), note.text)
                }),
            )
            .await?;
        let transcript = self.launch.data_dir.transcript(&workforce, session);
        crate::scrub::note_scrubbed(&transcript, written.id(), scrubbed);
        Ok(CommentId::from(written.id()))
    }

    /// Refuses a submission of `head` with something the policy leaves out of the history in a
    /// commit or in `message`, one with a commit that lacks the trailer the policy asks for, and one
    /// without that message when the policy has a use for it. Work without commits puts nothing
    /// into the history.
    async fn check_history(
        &self,
        workforce: WorkforceId,
        state: &State,
        item: TaskId,
        head: Option<CommitId>,
        message: Option<&str>,
    ) -> Result<(), SessionError> {
        let message = message.filter(|message| !message.trim().is_empty());
        let Some(head) = head else {
            return match message {
                Some(_) => Err(SessionError::UnusedMessage),
                None => Ok(()),
            };
        };
        let config = state.history_config();
        match (config.submit_message(), message) {
            (SubmitMessage::SquashedCommit, None) => return Err(SessionError::NoCommitMessage),
            (SubmitMessage::PullRequest, None) => return Err(SessionError::NoPullRequestMessage),
            (SubmitMessage::Unused, Some(_)) => return Err(SessionError::UnusedMessage),
            (SubmitMessage::SquashedCommit | SubmitMessage::PullRequest, Some(_))
            | (SubmitMessage::Unused, None) => {}
        }
        let branch = task_branch(item);
        let names = message
            .map(|message| state.left_out_in(message, &branch))
            .unwrap_or_default();
        if !names.is_empty() {
            return Err(SessionError::LeftOutOfMessage { names });
        }
        let leaves_out = match (config.attribution, config.task_reference) {
            (
                AttributionConfig::Agent,
                TaskReferenceConfig::Included | TaskReferenceConfig::Trailer,
            ) => false,
            (AttributionConfig::Principal, _) | (_, TaskReferenceConfig::Omitted) => true,
        };
        if !leaves_out && !config.agent_writes_trailer() {
            return Ok(());
        }
        let (repository, target) = (self.bare_repository(workforce), target_of(state, item)?);
        let (written, base, principal) = blocking(move || {
            let git = GitCli::open(&repository)?;
            let tip = git.branch_head(&target)?;
            let base = git.merge_base(tip, head)?.unwrap_or(tip);
            let principal = git.configured_identity().ok();
            Ok::<_, VcsError>((git.written_commits(&target, head)?, base, principal))
        })
        .await??;
        let commits = state.refused_commits(item, &written, &branch);
        if commits.is_empty() {
            return Ok(());
        }
        let by_agent = commits.iter().any(|commit| commit.by_agent);
        Err(SessionError::RefusedCommits {
            principal: principal.filter(|_| by_agent),
            commits,
            base,
        })
    }

    /// Scrubs `note` as [`Daemon::author`] would for who it is by, and counts what was scrubbed.
    async fn scrub_note(&self, loaded: &Loaded, note: &mut ClosingNote) -> ScrubCounts {
        let session = match &note.by {
            Actor::Principal(_) => return ScrubCounts::default(),
            Actor::Agent { session, .. } => Some(*session),
            Actor::Daemon(_) => None,
        };
        self.scrub_texts(loaded, session, vec![&mut note.text])
            .await
    }

    /// Ends a live session of this machine and applies what follows to its item. Ending one that
    /// has ended already only makes sure its task is stopped.
    ///
    /// A submission whose checks have not passed yet is not ended: its checks start, and the
    /// answer says so.
    pub(crate) async fn finish_session(
        self: &Arc<Self>,
        workforce: WorkforceId,
        loaded: &Arc<Loaded>,
        session: SessionId,
        end: SessionEnd,
    ) -> Result<EndAnswer, SessionError> {
        let _ending = self.ending.lock(session).await;
        let state = self.snapshot(loaded).await?;
        let folded = state
            .session(session)
            .ok_or(SessionError::UnknownSession(session))?;
        if folded.device() != self.device() {
            return Err(SessionError::NotOurs(session));
        }
        if !folded.is_live() {
            self.runners.stop(session, Stop::Now);
            return Ok(EndAnswer::Ended);
        }
        let principal = self.principal_of_device(&state)?;
        let item = folded.task();
        let role = folded.role();
        let head = match &end {
            SessionEnd::Finish(Finish::Submit { .. }) => match self.submissions.passed(session) {
                // Checks that passed end the session with the commit they ran on: what the agent
                // committed since is not copied, and neither runs them again nor goes unrebased.
                Some(checked) => Some(checked),
                // The agent rebased the branch onto the target before it submitted (`wf work
                // submit`), unless it is approved already; either way what it committed is
                // copied into this repository now.
                None => {
                    let mode = if state.rebases_at_submit(session) {
                        ImportMode::Submission
                    } else {
                        ImportMode::InProgress
                    };
                    self.import_commits(workforce, loaded, &state, item, mode)
                        .await?
                }
            },
            SessionEnd::Finish(
                Finish::Release { .. } | Finish::Reviewed | Finish::Supervised | Finish::Diagnosed,
            )
            | SessionEnd::Interruption(_) => {
                // What the work has got to stays on the branch of the item, for the next session
                // and for the principal to look at; the end names it.
                match role {
                    SessionRole::Work => {
                        match self
                            .import_commits(workforce, loaded, &state, item, ImportMode::InProgress)
                            .await
                        {
                            Ok(head) => head,
                            Err(error) => {
                                tracing::warn!(
                                    "could not copy the commits of session {}: {}",
                                    session.short(),
                                    crate::explain(&error)
                                );
                                None
                            }
                        }
                    }
                    SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose => {
                        None
                    }
                }
            }
        };
        let Closing {
            reason,
            actor,
            message,
            note,
            head,
        } = state
            .closing(session, &end, head)
            .ok_or(SessionError::UnknownSession(session))?;
        // A submission with open change requests is refused before anything is written.
        state
            .check_policy(&EventBody::SessionEnded(SessionEnded {
                session,
                reason,
                because: None,
                head,
            }))
            .map_err(|violation| SessionError::Authoring(violation.into()))?;
        if let SessionEnd::Finish(Finish::Submit { .. }) = &end {
            let message = message.as_ref().map(|message| message.text.as_str());
            self.check_history(workforce, &state, item, head, message)
                .await?;
        }
        // A submission made without knowing what was written for the session meanwhile is
        // refused, before any check runs, with what that was. Nothing is told in another way until
        // the submission is decided.
        let _telling = match &end {
            SessionEnd::Finish(Finish::Submit { .. }) => Some(self.telling.lock(session).await),
            SessionEnd::Finish(
                Finish::Release { .. } | Finish::Reviewed | Finish::Supervised | Finish::Diagnosed,
            )
            | SessionEnd::Interruption(_) => None,
        };
        // What is on its way is not told here too, nor what came after it, which the agent would
        // read in the wrong order.
        if let SessionEnd::Finish(Finish::Submit { .. }) = &end
            && self.records.is_underway(session)
        {
            self.submissions.went_on(session);
            return Ok(EndAnswer::Untold {
                told: wf_core::brief::underway_at_submit(),
            });
        }
        if let SessionEnd::Finish(Finish::Submit { .. }) = &end
            && let Some(told) = self.records.told(session)
            && let Some(untold) = super::brief::untold_at_submission(loaded, session, told).await
        {
            self.records.tell_now(session, untold.tells)?;
            self.submissions.went_on(session);
            return Ok(EndAnswer::Untold { told: untold.text });
        }
        // After what is untold, so that the agent reads a blocker it was not told of. Not a rule of
        // `check_policy`: a blocker written while the end is would refuse it halfway, with the
        // item moved already. The merge waits for that one.
        if let SessionEnd::Finish(Finish::Submit { .. }) = &end {
            let blockers = state.blockers_of_submission(session);
            if !blockers.is_empty() {
                self.submissions.went_on(session);
                return Err(SessionError::OpenBlockers { item, blockers });
            }
        }
        // The checks of the policy run on the submission before anyone reviews it.
        if let (SessionEnd::Finish(finish @ Finish::Submit { .. }), Some(commit)) = (&end, head)
            && !self.submission_checked(session, commit)
        {
            let checks = Self::checks_of(&state)?;
            if !checks.is_empty() {
                let submission = Submission {
                    workforce,
                    session,
                    item,
                    commit,
                    finish: finish.clone(),
                };
                return self.begin_submission_checks(loaded, submission, checks);
            }
        }
        // The comments come first: once the session has ended it can no longer write.
        if let Some(message) = message {
            self.write_closing_note(workforce, loaded, &state, session, message)
                .await?;
        }
        let because = match note {
            Some(note) => Some(
                self.write_closing_note(workforce, loaded, &state, session, note)
                    .await?,
            ),
            None => None,
        };
        // Before the end is written, which may be the last that is seen of the agent's files: the
        // turn does not come to its own snapshot once the session ended, and a merge removes them.
        match (&role, &end) {
            (
                SessionRole::Work,
                SessionEnd::Finish(Finish::Submit { .. } | Finish::Release { .. }),
            ) => {
                let point = because.map_or(SnapshotPoint::TurnEnd, SnapshotPoint::Comment);
                self.snapshot_work(workforce, loaded, item, session, point)
                    .await;
            }
            // Not once the harness has closed, though a stop lets it run until then: the end lets
            // the next session into the same repository, whose changes are not this one's. The
            // note is the daemon's or the principal's, so it shows no work.
            (SessionRole::Work, SessionEnd::Interruption(_)) => {
                self.snapshot_interrupted(workforce, loaded, item, session, SnapshotPoint::TurnEnd)
                    .await;
            }
            (
                SessionRole::Work,
                SessionEnd::Finish(Finish::Reviewed | Finish::Supervised | Finish::Diagnosed),
            )
            | (SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose, _) => {}
        }
        // The item moves while the session still holds it, so that it is never ready in between.
        // A move that could not be written is tried again with the whole end, which is not
        // written before it; one that is refused does not hold up the end.
        let effect = match state.after_end(session, reason, head) {
            None | Some(AfterEnd::Nothing) => Ok(None),
            Some(AfterEnd::MoveTo(to)) => self
                .move_task_once(loaded, &state, principal, item, to, because, session)
                .await
                .map(|()| None),
            Some(AfterEnd::MergeThenDone { commit, wait_in }) => {
                // Reserved before the move, which wakes the dispatcher: none of its retries may
                // merge the item before the session's first attempt.
                let first_attempt = loaded.merges.reserve(MergeRequest {
                    item,
                    commit,
                    because,
                    attempt: Attempt::First { session },
                });
                match wait_in {
                    Some(to) => self
                        .move_task_once(loaded, &state, principal, item, to, because, session)
                        .await
                        .map(|()| Some(first_attempt)),
                    None => Ok(Some(first_attempt)),
                }
            }
        };
        if let Err(error) = &effect
            && error.is_failed_write()
        {
            return effect.map(|_| EndAnswer::Ended);
        }
        self.author(
            loaded,
            actor,
            EventBody::SessionEnded(SessionEnded {
                session,
                reason,
                because,
                head,
            }),
        )
        .await?;
        self.submissions.clear(session);
        // The merge task merges it after the merges before it, now that the submission is
        // written; one that waits on the principal is told of by the dispatcher, which queues it
        // again.
        let effect = effect.map(|first_attempt| first_attempt.map(Reservation::queue));
        tracing::info!("session {}: ended, {reason:?}", session.short());
        let how = match end {
            SessionEnd::Finish(_) => Stop::AfterTurn,
            SessionEnd::Interruption(_) => Stop::Now,
        };
        // The task of a running session removes its directory once the harness has closed, so that
        // nothing the agent still runs writes into it.
        let running = self.runners.is_running(session);
        self.runners.stop(session, how);
        if !running {
            self.count_usage(workforce, loaded, session).await;
            self.discard_session_directory(workforce, item, session, role)
                .await;
        }
        effect?;
        Ok(EndAnswer::Ended)
    }

    /// Ends `session`, which runs on another device of this principal that has been gone for
    /// longer than the lease, `LeaseExpired`, so that a session started here takes over what it
    /// claimed. The comment before the end says which device was gone and since when.
    pub(super) async fn take_over(
        &self,
        loaded: &Loaded,
        session: SessionId,
        presence: &Presence,
    ) -> Result<(), SessionError> {
        let _ending = self.ending.lock(session).await;
        let state = self.snapshot(loaded).await?;
        let folded = state
            .session(session)
            .ok_or(SessionError::UnknownSession(session))?;
        if !folded.is_live() {
            return Ok(());
        }
        let Closing {
            reason,
            actor,
            message: _,
            note: _,
            head,
        } = state
            .closing(
                session,
                &SessionEnd::Interruption(Interruption::LeaseExpired),
                None,
            )
            .ok_or(SessionError::UnknownSession(session))?;
        let device = folded.device();
        let silent_since = i64::try_from(presence.silent_since_ms(device))
            .ok()
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok())
            .map_or_else(
                || "a while".to_string(),
                |at| at.strftime("%Y-%m-%d %H:%M:%S UTC").to_string(),
            );
        let note = format!(
            "Taken over: device {} was not heard from since {silent_since}, longer than the lease \
             of {}.",
            crate::peers::peer_label(&state, device),
            humantime::format_duration(state.lease()),
        );
        let written = self
            .author(
                loaded,
                actor.clone(),
                EventBody::Commented(Commented::plain(folded.task().into(), note)),
            )
            .await?;
        let because = Some(CommentId::from(written.id()));
        // The item goes back as after any interruption, while the session still holds it: the
        // start that takes over moves it on at once, and one that fails leaves it ready again.
        if let Some(AfterEnd::MoveTo(to)) = state.after_end(session, reason, head) {
            let principal = self.principal_of_device(&state)?;
            self.move_task_once(
                loaded,
                &state,
                principal,
                folded.task(),
                to,
                because,
                session,
            )
            .await?;
        }
        self.author(
            loaded,
            actor,
            EventBody::SessionEnded(SessionEnded {
                session,
                reason,
                because,
                head,
            }),
        )
        .await?;
        tracing::info!(
            "session {}: taken over from device {}, gone since {silent_since}",
            session.short(),
            device.fmt_short()
        );
        Ok(())
    }

    /// `body`, written for the work session `session`, with the head it names. Only a comment on
    /// its item names one, and only when the branch moved since the log named one for the session
    /// last: the commits are copied into this repository first, so that they exist here when the
    /// event is written. The agent never names a head itself, so one it brings is dropped. A
    /// comment is not held up by commits that cannot be copied; the end of the session names them.
    pub(crate) async fn with_head(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
        body: EventBody,
    ) -> EventBody {
        let EventBody::Commented(comment) = body else {
            return body;
        };
        let comment = Commented {
            head: None,
            ..comment
        };
        let head = self
            .moved_head(workforce, loaded, session, comment.item)
            .await;
        EventBody::Commented(Commented { head, ..comment })
    }

    async fn moved_head(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
        item: ItemId,
    ) -> Option<CommitId> {
        let state = self.snapshot(loaded).await.ok()?;
        let folded = state.session(session)?;
        if folded.role() != SessionRole::Work || folded.task() != item || !folded.is_live() {
            return None;
        }
        let item = folded.task();
        let head = match self
            .import_commits(workforce, loaded, &state, item, ImportMode::InProgress)
            .await
        {
            Ok(head) => head?,
            Err(error) => {
                tracing::warn!(
                    "could not copy the commits of session {}: {}",
                    session.short(),
                    crate::explain(&error)
                );
                return None;
            }
        };
        (folded.head() != Some(head)).then_some(head)
    }

    /// The commit the target of `item` is at in the principal's repository.
    pub(crate) async fn target_commit(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        item: TaskId,
    ) -> Result<CommitId, SessionError> {
        let state = self.snapshot(loaded).await?;
        let target = target_of(&state, item)?;
        let repository = self.bare_repository(workforce);
        Ok(blocking(move || GitCli::open(&repository)?.branch_head(&target)).await??)
    }

    /// Copies the commits of the agent's repository for `item` into the principal's, as `mode`
    /// says, and returns the head of the branch of `item` there if it has commits of its own. A
    /// submission that lacks the tip of the target is refused before anything is written: the
    /// session goes on and rebases again.
    pub(super) async fn import_commits(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
        mode: ImportMode,
    ) -> Result<Option<CommitId>, SessionError> {
        let repository = self.bare_repository(workforce);
        let target = target_of(state, item)?;
        let agent_repository = task_repository(&self.workforce_directory(workforce), item);
        let branch = task_branch(item);
        let onto = target.clone();
        let _writing = loaded.task_refs.lock().await;
        let imported = blocking(move || {
            let git = GitCli::open(&repository)?;
            let import = git.import_commits(&agent_repository, item, &onto, mode)?;
            let head = match import {
                Import::Imported { commit } => commit,
                Import::BehindTarget => return Ok(Err(())),
                // Nothing in the agent's repository: what an earlier session imported stays.
                Import::NoCommits => match git.branch_head(&branch) {
                    Ok(head) => head,
                    Err(VcsError::NoBranch(_)) => return Ok(Ok(None)),
                    Err(error) => return Err(error),
                },
            };
            Ok::<_, VcsError>(Ok((git.commits_ahead(&onto, head)? > 0).then_some(head)))
        })
        .await??;
        loaded.commits.copied_here();
        imported.map_err(|()| SessionError::BehindTarget { target })
    }
}

/// The branch that the work of `item` merges into.
fn target_of(state: &State, item: TaskId) -> Result<String, SessionError> {
    let target = state
        .target_of_id(item)
        .ok_or(SessionError::UnknownTask(item))?;
    Ok(target.to_string())
}
