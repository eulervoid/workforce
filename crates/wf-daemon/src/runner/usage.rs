//! Counting what a session used from its transcript, which never leaves this device, into a
//! `SessionUsage` and a `SessionTime` that every device reads (SPEC §13).

use std::io::{BufRead, BufReader};
use std::path::Path;

use wf_core::event::{EventBody, SessionTime, SessionUsage};
use wf_core::id::{HashId, SessionId, WorkforceId};
use wf_core::identity::Actor;
use wf_core::session::Session;
use wf_harness::TranscriptEntry;
use wf_harness::usage::Count;

use super::{SessionError, blocking};
use crate::{Daemon, Loaded};

impl Daemon {
    /// Counts `session`, which ran on this device and ended, from its transcript, into what it
    /// used and where its time went, each unless the log has that count already. Called once its harness has closed, so that the transcript is
    /// whole; a failure is only logged, and the next daemon start tries again.
    pub(super) async fn count_usage(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
    ) {
        if let Err(error) = self.try_count_usage(workforce, loaded, session).await {
            tracing::warn!(
                "could not count what session {} used: {}",
                session.short(),
                wf_core::error_chain(&error)
            );
        }
    }

    async fn try_count_usage(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        session: SessionId,
    ) -> Result<(), SessionError> {
        let state = self.snapshot(loaded).await?;
        let Some(folded) = state.session(session) else {
            return Ok(());
        };
        if folded.device() != self.device() || folded.is_live() {
            return Ok(());
        }
        let path = self.launch.data_dir.transcript(&workforce, session);
        let Some(Count { usage, tool_time }) = blocking(move || count_transcript(&path)).await??
        else {
            return Ok(());
        };
        let mut bodies = Vec::new();
        if folded.usage() != Some(&usage) {
            bodies.push(EventBody::SessionUsage(SessionUsage { session, usage }));
        }
        if folded.tool_time() != Some(&tool_time) {
            bodies.push(EventBody::SessionTime(SessionTime { session, tool_time }));
        }
        if bodies.is_empty() {
            return Ok(());
        }
        let principal = self.principal_of_device(&state)?;
        for body in bodies {
            self.author(loaded, Actor::Daemon(principal), body).await?;
        }
        Ok(())
    }

    /// Counts the sessions of this device that ended without a count, as those that ended before
    /// counting was, or while their daemon was stopped, and those an older counting counted.
    pub(crate) async fn count_ended_sessions(&self, workforce: WorkforceId, loaded: &Loaded) {
        let Ok(state) = self.snapshot(loaded).await else {
            return;
        };
        let uncounted: Vec<SessionId> = state
            .sessions()
            .filter(|session| session.device() == self.device() && !session.is_live())
            .filter(|session| !self.runners.is_running(session.id()))
            .filter(|session| needs_counting(session))
            .map(Session::id)
            .collect();
        for session in uncounted {
            self.count_usage(workforce, loaded, session).await;
        }
    }
}

/// Whether the log has no count of `session` by this version of the counting, of what it used or
/// of where its time went.
fn needs_counting(session: &Session) -> bool {
    let counting = wf_harness::usage::COUNTING;
    session
        .usage()
        .is_none_or(|usage| usage.counting < counting)
        || session
            .tool_time()
            .is_none_or(|tool_time| tool_time.counting < counting)
}

/// What the transcript at `path` says its session used; `None` when there is no transcript. A
/// line that is not an entry, as the last one of a daemon that stopped while writing it, is left
/// out.
fn count_transcript(path: &Path) -> Result<Option<Count>, SessionError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(SessionError::Io {
                path: path.to_owned(),
                source,
            });
        }
    };
    let mut entries = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|source| SessionError::Io {
            path: path.to_owned(),
            source,
        })?;
        if let Ok(entry) = serde_json::from_str::<TranscriptEntry>(&line) {
            entries.push(entry);
        }
    }
    Ok(Some(wf_harness::usage::count(&entries)))
}
