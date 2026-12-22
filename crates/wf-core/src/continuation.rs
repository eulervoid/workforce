//! Whether a work session goes on in the conversation its agent had in the task's previous work
//! session, or starts a new one. While the provider still has the conversation in its prompt
//! cache, going on in it is cheap, and the agent knows what it did and why; once the cache is
//! cold, all of it is processed again at full price, and a new conversation is better.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::{SessionId, TaskId};
use crate::identity::{AgentId, DeviceKey};
use crate::item::TaskState;
use crate::name::HarnessName;
use crate::session::{EndReason, Session, SessionRole};
use crate::state::{AgentDefinition, State};

/// How long after the agent last sent something its conversation is continued: a duration such as
/// `"55m"`, or `"never"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum ContinueWithin {
    Never,
    For(Duration),
}

impl TryFrom<String> for ContinueWithin {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        if text == "never" {
            return Ok(Self::Never);
        }
        humantime_serde::re::humantime::parse_duration(&text)
            .map(Self::For)
            .map_err(|error| {
                format!("`{text}` is neither a duration such as \"55m\" nor \"never\": {error}")
            })
    }
}

/// What an agent runs on, as its definition says: another harness does not have its
/// conversations, and another model does not have its cache.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunsOn {
    pub harness: HarnessName,
    /// `None` for the harness's own default.
    pub model: Option<String>,
}

impl RunsOn {
    pub fn of(definition: &AgentDefinition) -> Self {
        Self {
            harness: definition.harness.clone(),
            model: definition.model.clone(),
        }
    }
}

/// The conversation of a session that is over, as the device that ran it kept it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastConversation {
    pub runs_on: RunsOn,
    /// When the agent last sent something in it, in milliseconds since the epoch.
    pub last_sent_ms: u64,
}

/// A work session about to start.
#[derive(Clone, Copy, Debug)]
pub struct NextWork<'a> {
    pub task: TaskId,
    pub agent: &'a AgentId,
    pub device: DeviceKey,
    pub runs_on: &'a RunsOn,
}

impl State {
    /// The session whose conversation `next` goes on in at `now_ms`; `None` when it starts a new
    /// one. `conversation` looks up what this device kept of the conversation of a session.
    ///
    /// It goes on only in that of the task's previous work session, by the same agent on the same
    /// device, that submitted work which came back. A session that ended otherwise was stuck, and
    /// a new conversation is the better attempt.
    pub fn conversation_to_continue(
        &self,
        next: NextWork<'_>,
        within: ContinueWithin,
        now_ms: u64,
        conversation: impl FnOnce(SessionId) -> Option<PastConversation>,
    ) -> Option<SessionId> {
        let ContinueWithin::For(within) = within else {
            return None;
        };
        let previous = self.work_that_came_back(next.task)?;
        if previous.agent() != next.agent || previous.device() != next.device {
            return None;
        }
        let past = conversation(previous.id())?;
        let age = Duration::from_millis(now_ms.saturating_sub(past.last_sent_ms));
        (past.runs_on == *next.runs_on && age <= within).then(|| previous.id())
    }

    /// The previous work session of `task`, when it submitted its work and the task is open again.
    fn work_that_came_back(&self, task: TaskId) -> Option<&Session> {
        if self.live_state(task) != Some(TaskState::Open) {
            return None;
        }
        self.sessions_of(task)
            .filter(|session| session.role() == SessionRole::Work)
            .max_by_key(|session| session.started())
            .filter(|session| {
                session
                    .ended()
                    .is_some_and(|ended| ended.reason == EndReason::Submitted)
            })
    }
}
