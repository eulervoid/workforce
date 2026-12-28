//! Claims across devices, as the log has them after a sync: a session of this device whose claim
//! an earlier one holds ends `Outclaimed`, and one that another device ended while this one was
//! gone is stopped.

use std::collections::BTreeMap;
use std::sync::Arc;

use wf_core::event::{Commented, EventBody};
use wf_core::id::{CommentId, HashId, SessionId, TaskId, WorkforceId};
use wf_core::lifecycle::{Interruption, SessionEnd};
use wf_core::session::{EndReason, Session, SessionRole};
use wf_vcs::{ImportMode, task_repository};

use super::snapshots::SnapshotPoint;
use super::{SessionError, Stop};

use crate::{Daemon, Loaded};

impl Daemon {
    /// Ends the sessions of this device that lost their claim to an earlier one, at once and
    /// keeping their commits: the end names the head of a work session's branch.
    pub(super) async fn end_lost_claims(
        self: &Arc<Self>,
        workforce: WorkforceId,
        loaded: &Arc<Loaded>,
    ) {
        let device = self.device();
        let Ok(lost) = self
            .read(loaded, move |state| state.outclaimed(device))
            .await
        else {
            return;
        };
        for session in lost {
            let ended = self
                .finish_session(
                    workforce,
                    loaded,
                    session,
                    SessionEnd::Interruption(Interruption::Outclaimed),
                )
                .await;
            match ended {
                Ok(_) => tracing::info!(
                    "session {}: an earlier claim holds its task",
                    session.short()
                ),
                Err(error) => tracing::warn!(
                    "could not end session {}, which lost its claim: {}",
                    session.short(),
                    crate::explain(&error)
                ),
            }
        }
    }

    /// Stops the harnesses of the sessions that run here but ended on another device, which took
    /// them over while this one was gone. A work session's commits are copied first and its last
    /// head is named in a comment, so they reach every device and the next brief names them; what
    /// it did not commit is in a last snapshot here.
    pub(super) async fn stop_sessions_ended_elsewhere(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
    ) {
        let running = self.runners.running();
        let Ok(ended) = self
            .read(loaded, move |state| {
                running
                    .into_iter()
                    .filter(|session| {
                        state
                            .session(*session)
                            .is_some_and(|folded| !folded.is_live())
                    })
                    .collect::<Vec<SessionId>>()
            })
            .await
        else {
            return;
        };
        for session in ended {
            if let Err(error) = self.stop_ended_elsewhere(workforce, loaded, session).await {
                tracing::warn!(
                    "could not name the last head of session {}, which was taken over: {}",
                    session.short(),
                    crate::explain(&error)
                );
            }
            self.runners.stop(session, Stop::Now);
        }
    }

    /// Stops every session of this machine, which was removed. Those still live in the log here end
    /// as interrupted: to the others they ended with the removal. Their commits stay in the
    /// repositories here.
    pub(super) async fn stop_as_removed(
        self: &Arc<Self>,
        workforce: WorkforceId,
        loaded: &Arc<Loaded>,
    ) {
        let own = self.device();
        let live = self
            .read(loaded, move |state| {
                state
                    .live_sessions()
                    .filter(|session| session.device() == own)
                    .map(|session| session.id())
                    .collect::<Vec<SessionId>>()
            })
            .await
            .unwrap_or_default();
        for session in live {
            let end = SessionEnd::Interruption(Interruption::Interrupted);
            match self.finish_session(workforce, loaded, session, end).await {
                Ok(_) => tracing::info!("session {session}: stopped, this machine was removed"),
                Err(error) => tracing::warn!(
                    "could not end session {session} of this machine, which was removed: {}",
                    crate::explain(&error)
                ),
            }
        }
        // Those that the log says ended, and those that could not be ended.
        let running = self.runners.running();
        let left = self
            .read(loaded, move |state| {
                running
                    .into_iter()
                    .filter(|session| state.session(*session).is_some())
                    .collect::<Vec<SessionId>>()
            })
            .await
            .unwrap_or_default();
        for session in left {
            self.runners.stop(session, Stop::Now);
        }
    }

    async fn stop_ended_elsewhere(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
    ) -> Result<(), SessionError> {
        // An end of this device's own holds the lock until it has stopped the task itself.
        let _ending = self.ending.lock(session).await;
        if !self.runners.is_running(session) {
            return Ok(());
        }
        self.name_last_head(workforce, loaded, session).await
    }

    /// Names the last heads of the work sessions of this device that another took over while no
    /// daemon ran here, as [`Daemon::stop_sessions_ended_elsewhere`] does for one that runs: of
    /// each task the latest session here, whose commits are the last ones in its repository.
    pub(crate) async fn name_heads_left_behind(&self, workforce: WorkforceId, loaded: &Loaded) {
        let device = self.device();
        let Ok(latest) = self
            .read(loaded, move |state| {
                let mut latest: BTreeMap<TaskId, &Session> = BTreeMap::new();
                for session in state.sessions().filter(|session| {
                    session.device() == device && session.role() == SessionRole::Work
                }) {
                    let known = latest.entry(session.task()).or_insert(session);
                    if known.started() < session.started() {
                        *known = session;
                    }
                }
                latest
                    .into_values()
                    .filter(|session| {
                        session
                            .ended()
                            .is_some_and(|ended| ended.reason == EndReason::LeaseExpired)
                    })
                    .map(|session| (session.task(), session.id()))
                    .collect::<Vec<_>>()
            })
            .await
        else {
            return;
        };
        let directory = self.workforce_directory(workforce);
        for (task, session) in latest {
            if !task_repository(&directory, task).is_dir() {
                continue;
            }
            if let Err(error) = self.name_last_head(workforce, loaded, session).await {
                tracing::warn!(
                    "could not name the last head of session {}, which was taken over: {}",
                    session.short(),
                    crate::explain(&error)
                );
            }
        }
    }

    async fn name_last_head(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
    ) -> Result<(), SessionError> {
        let state = self.snapshot(loaded).await?;
        let folded = state
            .session(session)
            .ok_or(SessionError::UnknownSession(session))?;
        if folded.role() != SessionRole::Work {
            return Ok(());
        }
        let item = folded.task();
        let head = self
            .import_commits(workforce, loaded, &state, item, ImportMode::InProgress)
            .await?;
        let Some(head) = head.filter(|head| folded.head() != Some(*head)) else {
            self.snapshot_interrupted(workforce, loaded, item, session, SnapshotPoint::TurnEnd)
                .await;
            return Ok(());
        };
        let note = format!(
            "This session was taken over while its device was gone; its last commit is {}.",
            head.short()
        );
        let written = self
            .author(
                loaded,
                folded.actor(),
                EventBody::Commented(Commented {
                    head: Some(head),
                    ..Commented::plain(item.into(), note)
                }),
            )
            .await?;
        let point = SnapshotPoint::Comment(CommentId::from(written.id()));
        self.snapshot_interrupted(workforce, loaded, item, session, point)
            .await;
        tracing::info!(
            "session {}: taken over elsewhere, its last head {} named",
            session.short(),
            head.short()
        );
        Ok(())
    }
}
