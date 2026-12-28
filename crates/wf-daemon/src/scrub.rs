//! What the daemon scrubs before it writes it where every member reads it: the transcripts of its
//! sessions, and what agents, or the daemon for them, write into the log (SPEC §13). What a
//! principal writes is theirs, and stays.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use jiff::Timestamp;
use wf_core::event::{BundleChange, Change, EventBody};
use wf_core::id::{EventId, SessionId};
use wf_harness::{Direction, TranscriptEntry, TranscriptLine};
use wf_scrub::{KnownValue, Pattern, ScrubCounts, ScrubRules, Scrubber};
use wf_vcs::GitCli;

use crate::caller::{SESSION_TOKEN_VARIABLE, Token};
use crate::machine_config::MachineConfig;
use crate::{Daemon, Loaded};

/// The scrubbers of the sessions that run here, and the config others are made from.
#[derive(Default)]
pub(crate) struct Scrubbers {
    running: Mutex<BTreeMap<SessionId, Arc<Scrubber>>>,
    /// The machine config as it was last read without an error, so that a broken one does not let
    /// through what it named.
    config: Mutex<MachineConfig>,
}

impl Scrubbers {
    pub(crate) fn note_config(&self, config: &MachineConfig) {
        *self
            .config
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config.clone();
    }

    /// Makes the scrubber of `session`, whose agent starts with what `config` gives it and `token`,
    /// and keeps it while the session runs: a config that changes meanwhile does not change what
    /// the agent knows. Reads the history of `git`.
    pub(crate) fn open(
        &self,
        session: SessionId,
        config: &MachineConfig,
        token: &Token,
        git: &GitCli,
    ) -> Arc<Scrubber> {
        let mut rules = rules(config, Some(git));
        rules.known.push(KnownValue {
            kind: SESSION_TOKEN_VARIABLE.to_string(),
            value: token.to_string(),
        });
        let scrubber = Arc::new(Scrubber::new(rules));
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session, Arc::clone(&scrubber));
        scrubber
    }

    pub(crate) fn close(&self, session: SessionId) {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&session);
    }

    fn of_session(&self, session: SessionId) -> Option<Arc<Scrubber>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session)
            .cloned()
    }
}

/// What `config` says to scrub, and the addresses that the history of `git` has published already.
pub(crate) fn rules(config: &MachineConfig, git: Option<&GitCli>) -> ScrubRules {
    let published_emails = match git.map(GitCli::author_emails) {
        Some(Ok(emails)) => emails,
        Some(Err(error)) => {
            tracing::warn!(
                "could not read the authors, so their addresses are scrubbed too: {}",
                crate::explain(&error)
            );
            Default::default()
        }
        None => Default::default(),
    };
    ScrubRules {
        known: config.secrets(&|name| std::env::var(name).ok()),
        patterns: config
            .scrub
            .patterns
            .iter()
            .map(|pattern| Pattern {
                kind: pattern.kind.clone(),
                regex: pattern.regex.0.clone(),
            })
            .collect(),
        exceptions: config
            .scrub
            .exceptions
            .iter()
            .map(|exception| exception.0.clone())
            .collect(),
        published_emails,
    }
}

impl Daemon {
    /// Scrubs `body`, written by the agent of `session`, or with `None` by the daemon, which may
    /// quote an agent or the output of a check.
    pub(crate) async fn scrub_body(
        &self,
        loaded: &Loaded,
        session: Option<SessionId>,
        mut body: EventBody,
    ) -> (EventBody, ScrubCounts) {
        let scrubbed = self.scrub_texts(loaded, session, texts(&mut body)).await;
        (body, scrubbed)
    }

    /// Scrubs `texts`, written by the agent of `session`, or with `None` by the daemon.
    pub(crate) async fn scrub_texts(
        &self,
        loaded: &Loaded,
        session: Option<SessionId>,
        texts: Vec<&mut String>,
    ) -> ScrubCounts {
        let mut scrubbed = ScrubCounts::default();
        if texts.is_empty() {
            return scrubbed;
        }
        let scrubber = match session.and_then(|session| self.scrubbers.of_session(session)) {
            Some(scrubber) => scrubber,
            None => {
                // Read anew, or as it was before it broke.
                let _ = self.machine_config();
                let config = self
                    .scrubbers
                    .config
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                let git = loaded.bare.get().cloned();
                crate::runner::blocking(move || Scrubber::new(rules(&config, git.as_ref())))
                    .await
                    .map(Arc::new)
                    .unwrap_or_default()
            }
        };
        for text in texts {
            scrubbed.add(scrubber.scrub(text));
        }
        scrubbed
    }
}

/// The texts of `body` that an agent can write.
fn texts(body: &mut EventBody) -> Vec<&mut String> {
    match body {
        EventBody::Commented(comment) => std::iter::once(&mut comment.text)
            .chain(comment.lines.as_mut().map(|lines| &mut lines.quote))
            .collect(),
        EventBody::TaskCreated(created) => vec![&mut created.title, &mut created.body],
        EventBody::BundleCreated(created) => vec![&mut created.title, &mut created.body],
        EventBody::TaskEdited(edited) => edited
            .changes
            .iter_mut()
            .filter_map(|change| match change {
                Change::Title(text) | Change::Body(text) => Some(text),
                Change::Priority(_)
                | Change::Labels(_)
                | Change::Requires(_)
                | Change::ReviewLevel(_)
                | Change::StepDone { .. }
                | Change::RecoveryLevel(_)
                | Change::Bundle(_)
                | Change::Target(_) => None,
            })
            .collect(),
        EventBody::BundleEdited(edited) => edited
            .changes
            .iter_mut()
            .filter_map(|change| match change {
                BundleChange::Title(text) | BundleChange::Body(text) => Some(text),
                BundleChange::Priority(_) | BundleChange::Target(_) => None,
            })
            .collect(),
        EventBody::HoldPlaced(hold) => hold.note.iter_mut().collect(),
        EventBody::Genesis(_)
        | EventBody::PolicySet(_)
        | EventBody::AgentDefined(_)
        | EventBody::AgentRemoved(_)
        | EventBody::InviteCreated(_)
        | EventBody::DeviceBound(_)
        | EventBody::DeviceProfile(_)
        | EventBody::ForkAnnounced(_)
        | EventBody::TaskMoved(_)
        | EventBody::TaskLinked(_)
        | EventBody::ItemArchived(_)
        | EventBody::ItemUnarchived(_)
        | EventBody::SessionStarted(_)
        | EventBody::SessionEnded(_)
        | EventBody::Reviewed(_)
        | EventBody::Merged(_)
        | EventBody::TargetMoved(_)
        | EventBody::MergeClaimed(_)
        | EventBody::WorkforceRenamed(_)
        | EventBody::SessionUsage(_)
        | EventBody::MentionsRead(_)
        | EventBody::DraftRead(_)
        | EventBody::MemberJoined(_)
        | EventBody::SessionTime(_)
        | EventBody::CheckRun(_)
        | EventBody::HoldLifted(_)
        | EventBody::DeviceRemoved(_)
        | EventBody::OwnerAdded(_)
        | EventBody::OwnerRemoved(_)
        | EventBody::MemberRemoved(_)
        | EventBody::BundleMoved(_)
        | EventBody::Unknown { .. } => Vec::new(),
    }
}

/// Notes in the transcript at `path` what was `scrubbed` from the event `written` that its session
/// wrote into the log, where `wf session show` counts it: `{"wrote": <event>}`. Only logged when it
/// fails, as the event is written.
pub(crate) fn note_scrubbed(path: &Path, written: EventId, scrubbed: ScrubCounts) {
    if scrubbed.is_empty() {
        return;
    }
    let line = TranscriptLine {
        entry: TranscriptEntry {
            at: Timestamp::now(),
            direction: Direction::Wf,
            message: serde_json::json!({ "wrote": written.to_string() }),
        },
        scrubbed,
    };
    if let Err(error) = crate::runner::snapshots::append(path, &line) {
        tracing::warn!("cannot write {}: {error}", path.display());
    }
}
