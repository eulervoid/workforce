//! A compaction of the agent's context, folded from the updates the agent reports it with.

use serde_json::Value;

use super::text_of;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The session ended while it was still running.
    Unfinished,
    /// A status ACP does not name.
    Other(String),
}

impl CompactionStatus {
    fn parse(status: &str) -> Self {
        match status {
            "in_progress" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// The agent replaced its context by a summary of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compaction {
    pub(super) id: String,
    pub status: CompactionStatus,
    /// What the agent keeps of its context; empty while it did not say.
    pub summary: String,
    /// What went wrong, which may come before or after the status that says it failed.
    pub error: Option<String>,
}

impl Compaction {
    pub(super) fn new(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            status: CompactionStatus::Running,
            summary: String::new(),
            error: None,
        }
    }

    /// Takes in a `compaction_update`: a field left out stays as it is, and `null` clears it.
    pub(super) fn update(&mut self, update: &Value) {
        match update.get("status") {
            Some(Value::String(status)) => self.status = CompactionStatus::parse(status),
            Some(Value::Null) => self.status = CompactionStatus::Running,
            _ => {}
        }
        match update.get("summary") {
            Some(summary @ Value::Array(_)) => self.summary = text_of(summary),
            Some(Value::Null) => self.summary.clear(),
            _ => {}
        }
        match update.get("error") {
            Some(Value::String(error)) => self.error = Some(error.clone()),
            Some(Value::Null) => self.error = None,
            _ => {}
        }
    }

    /// Takes in the content of a `compaction_summary_chunk`: text joins the text before it.
    pub(super) fn append(&mut self, content: &Value) {
        self.summary
            .push_str(content["text"].as_str().unwrap_or_default());
    }

    /// The session ended.
    pub(super) fn end(&mut self) {
        if self.status == CompactionStatus::Running {
            self.status = CompactionStatus::Unfinished;
        }
    }
}
