//! The records of the sessions this daemon runs, with what each was told. The task of a session
//! tells it with its prompts; a submission refused for what is untold tells it too, as the output
//! of the agent's own command; and in ACP v2 a prompt sent during a turn tells it at once.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

use jiff::Timestamp;
use wf_core::id::SessionId;
use wf_core::told::Told;

use super::SessionError;
use super::resume::AgentSessionRecord;

#[derive(Default)]
pub(crate) struct SessionRecords {
    running: Mutex<BTreeMap<SessionId, Kept>>,
}

struct Kept {
    /// Where the record is kept, beside the transcript.
    path: PathBuf,
    record: AgentSessionRecord,
    /// What the session was told, with what its last prompt tells before the agent accepted it;
    /// the record keeps it once the agent did.
    told: Told,
    /// What a prompt sent during the turn tells, while the agent did not answer it: neither told
    /// nor to be told by anything else.
    underway: Option<Told>,
}

impl SessionRecords {
    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, Kept>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes the `record` of `session` at `path`, which was `told` so far, and keeps it here while
    /// the session runs.
    pub(super) fn open(
        &self,
        session: SessionId,
        path: PathBuf,
        record: AgentSessionRecord,
        told: Told,
    ) -> std::io::Result<()> {
        record.write(&path)?;
        self.lock().insert(
            session,
            Kept {
                path,
                record,
                told,
                underway: None,
            },
        );
        Ok(())
    }

    /// Forgets `session`, whose conversation closed, and keeps in its record when the agent
    /// `last_sent` something in it.
    pub(super) fn close(
        &self,
        session: SessionId,
        last_sent: Option<Timestamp>,
    ) -> std::io::Result<()> {
        let Some(mut kept) = self.lock().remove(&session) else {
            return Ok(());
        };
        kept.record.last_sent_ms = last_sent.and_then(|at| u64::try_from(at.as_millisecond()).ok());
        kept.record.write(&kept.path)
    }

    /// What `session` was told, if it runs here.
    pub(super) fn told(&self, session: SessionId) -> Option<Told> {
        self.lock().get(&session).map(|kept| kept.told.clone())
    }

    /// Notes that `session` is prompted now with a prompt that `tells`, which counts as told once
    /// the agent accepted it.
    pub(super) fn prompted(&self, session: SessionId, tells: Told) -> std::io::Result<()> {
        let mut running = self.lock();
        let Some(kept) = running.get_mut(&session) else {
            return Ok(());
        };
        kept.told.extend(tells);
        kept.record.prompted_ms = Some(wf_store::now_ms());
        kept.record.write(&kept.path)
    }

    /// Keeps what `session` was told in its record, once the agent accepted the prompt that told
    /// the last of it: a restart before then tells it again rather than never.
    pub(super) fn keep_told(&self, session: SessionId) -> std::io::Result<()> {
        let mut running = self.lock();
        let Some(kept) = running.get_mut(&session) else {
            return Ok(());
        };
        kept.keep_told()
    }

    /// Notes that a prompt that `tells` is sent to `session` during its turn: it counts as told
    /// once [`SessionRecords::underway_told`] says so.
    pub(super) fn send_underway(&self, session: SessionId, tells: Told) {
        if let Some(kept) = self.lock().get_mut(&session) {
            kept.underway = Some(tells);
        }
    }

    /// Whether a prompt sent to `session` during its turn is not answered yet.
    pub(super) fn is_underway(&self, session: SessionId) -> bool {
        self.lock()
            .get(&session)
            .is_some_and(|kept| kept.underway.is_some())
    }

    /// The agent took in the prompt sent during the turn: what it told is told, and kept.
    pub(super) fn underway_told(&self, session: SessionId) -> std::io::Result<()> {
        let mut running = self.lock();
        let Some(kept) = running.get_mut(&session) else {
            return Ok(());
        };
        let Some(tells) = kept.underway.take() else {
            return Ok(());
        };
        kept.told.extend(tells);
        kept.keep_told()
    }

    /// The agent did not take in the prompt sent during the turn: what it would have told is
    /// still untold.
    pub(super) fn underway_not_told(&self, session: SessionId) {
        if let Some(kept) = self.lock().get_mut(&session) {
            kept.underway = None;
        }
    }

    /// Tells `session` what `tells` at once and keeps it: the agent read it in the output of its
    /// own command.
    pub(super) fn tell_now(&self, session: SessionId, tells: Told) -> Result<(), SessionError> {
        let mut running = self.lock();
        let Some(kept) = running.get_mut(&session) else {
            return Ok(());
        };
        kept.told.extend(tells);
        kept.keep_told().map_err(|source| SessionError::Io {
            path: kept.path.clone(),
            source,
        })
    }
}

impl Kept {
    fn keep_told(&mut self) -> std::io::Result<()> {
        self.record.told = Some(self.told.comments.clone());
        self.record.told_body = self.told.body;
        self.record.write(&self.path)
    }
}
