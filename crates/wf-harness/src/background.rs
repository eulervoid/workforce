//! The work an ACP v2 agent keeps running in the background, also while it is idle: terminals,
//! tool calls and subagents it started in a turn that go on after the turn ended.

use std::collections::HashMap;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v2::schema as v2;

/// What the agent runs in the background, as its latest state said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Background {
    /// The agent does not say: it speaks v1, or leaves the list out of its states. That is not
    /// to say that nothing runs.
    #[default]
    Unreported,
    /// What runs, in the agent's order; empty when nothing does.
    Reported(Vec<BackgroundWork>),
}

impl Background {
    /// Whether the agent said that something runs in the background.
    pub fn is_running(&self) -> bool {
        match self {
            Background::Unreported => false,
            Background::Reported(work) => !work.is_empty(),
        }
    }

    /// What runs besides `kept`, in the agent's order: each item of `kept` stands for one that
    /// runs.
    pub fn besides(&self, kept: &[BackgroundWork]) -> Vec<BackgroundWork> {
        let Background::Reported(work) = self else {
            return Vec::new();
        };
        let mut unmatched = kept.to_vec();
        work.iter()
            .filter(
                |work| match unmatched.iter().position(|kept| kept == *work) {
                    Some(matched) => {
                        unmatched.remove(matched);
                        false
                    }
                    None => true,
                },
            )
            .cloned()
            .collect()
    }
}

/// One thing that runs in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundWork {
    pub kind: BackgroundKind,
    /// A terminal's command, a tool call's or a subagent's title, as the agent last gave it.
    pub title: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackgroundKind {
    Terminal,
    ToolCall,
    Subagent,
    /// Work of a kind ACP added later, or the agent's own.
    Other,
}

/// What background work wf can ask the agent to cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Cancellable {
    Terminal(v2::TerminalId),
    ToolCall(v2::ToolCallId),
}

/// What the agent told of a terminal or a tool call.
#[derive(Default)]
struct Known {
    title: Option<String>,
    /// It advertises `capabilities.cancel`.
    cancellable: bool,
}

impl Known {
    fn patch_title(&mut self, title: &MaybeUndefined<String>) {
        match title {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => self.title = None,
            MaybeUndefined::Value(title) => self.title = Some(title.clone()),
        }
    }

    fn patch_cancellable(&mut self, cancellable: Option<bool>) {
        if let Some(cancellable) = cancellable {
            self.cancellable = cancellable;
        }
    }
}

/// Whether a patch of capabilities lets wf cancel: `None` when it leaves them as they were.
fn cancel_patch<T>(capabilities: &MaybeUndefined<T>, cancel: impl Fn(&T) -> bool) -> Option<bool> {
    match capabilities {
        MaybeUndefined::Undefined => None,
        MaybeUndefined::Null => Some(false),
        MaybeUndefined::Value(capabilities) => Some(cancel(capabilities)),
    }
}

/// The terminals, tool calls and subagents of a session, as its updates upsert them, and the
/// background list of its latest state.
#[derive(Default)]
pub(crate) struct Tracked {
    terminals: HashMap<String, Known>,
    tool_calls: HashMap<String, Known>,
    subagents: HashMap<String, Option<String>>,
    listed: Option<Vec<v2::BackgroundWork>>,
}

impl Tracked {
    /// Takes in an update of the session itself.
    pub(crate) fn note(&mut self, update: &v2::SessionUpdate) {
        match update {
            v2::SessionUpdate::TerminalUpdate(terminal) => {
                let known = self
                    .terminals
                    .entry(terminal.terminal_id.0.to_string())
                    .or_default();
                known.patch_title(&terminal.command);
                known.patch_cancellable(cancel_patch(&terminal.capabilities, |capabilities| {
                    capabilities.cancel.is_some()
                }));
            }
            v2::SessionUpdate::ToolCallUpdate(call) => {
                let known = self
                    .tool_calls
                    .entry(call.tool_call_id.0.to_string())
                    .or_default();
                known.patch_title(&call.title);
                known.patch_cancellable(cancel_patch(&call.capabilities, |capabilities| {
                    capabilities.cancel.is_some()
                }));
            }
            v2::SessionUpdate::SubagentUpdate(subagent) => {
                let title = self
                    .subagents
                    .entry(subagent.session_id.0.to_string())
                    .or_default();
                match &subagent.title {
                    MaybeUndefined::Undefined => {}
                    MaybeUndefined::Null => *title = None,
                    MaybeUndefined::Value(new) => *title = Some(new.clone()),
                }
            }
            v2::SessionUpdate::StateUpdate(state) => {
                self.listed = state.background().map(<[_]>::to_vec);
            }
            v2::SessionUpdate::UserMessageChunk(_)
            | v2::SessionUpdate::UserMessage(_)
            | v2::SessionUpdate::AgentMessageChunk(_)
            | v2::SessionUpdate::AgentMessage(_)
            | v2::SessionUpdate::AgentThoughtChunk(_)
            | v2::SessionUpdate::AgentThought(_)
            | v2::SessionUpdate::ToolCallContentChunk(_)
            | v2::SessionUpdate::TerminalOutputChunk(_)
            | v2::SessionUpdate::PlanUpdate(_)
            | v2::SessionUpdate::PlanRemoved(_)
            | v2::SessionUpdate::AvailableCommandsUpdate(_)
            | v2::SessionUpdate::ConfigOptionUpdate(_)
            | v2::SessionUpdate::SessionInfoUpdate(_)
            | v2::SessionUpdate::UsageUpdate(_)
            | v2::SessionUpdate::Notice(_)
            | v2::SessionUpdate::CompactionUpdate(_)
            | v2::SessionUpdate::CompactionSummaryChunk(_)
            | v2::SessionUpdate::ReplayComplete(_)
            | v2::SessionUpdate::SessionMessage(_)
            | v2::SessionUpdate::SessionMessageChunk(_)
            | v2::SessionUpdate::Other(_)
            | _ => {}
        }
    }

    /// What runs in the background, as the latest state said.
    pub(crate) fn background(&self) -> Background {
        let Some(listed) = &self.listed else {
            return Background::Unreported;
        };
        Background::Reported(
            listed
                .iter()
                .map(|work| match work {
                    v2::BackgroundWork::Terminal(terminal) => BackgroundWork {
                        kind: BackgroundKind::Terminal,
                        title: self.title(&self.terminals, &terminal.terminal_id.0),
                    },
                    v2::BackgroundWork::ToolCall(call) => BackgroundWork {
                        kind: BackgroundKind::ToolCall,
                        title: self.title(&self.tool_calls, &call.tool_call_id.0),
                    },
                    v2::BackgroundWork::Subagent(subagent) => BackgroundWork {
                        kind: BackgroundKind::Subagent,
                        title: self
                            .subagents
                            .get(&*subagent.session_id.0)
                            .cloned()
                            .flatten(),
                    },
                    v2::BackgroundWork::Other(_) | _ => BackgroundWork {
                        kind: BackgroundKind::Other,
                        title: None,
                    },
                })
                .collect(),
        )
    }

    fn title(&self, known: &HashMap<String, Known>, id: &str) -> Option<String> {
        known.get(id).and_then(|known| known.title.clone())
    }

    /// The listed work that advertises `capabilities.cancel`.
    pub(crate) fn cancellable(&self) -> Vec<Cancellable> {
        let is_cancellable = |known: &HashMap<String, Known>, id: &str| {
            known.get(id).is_some_and(|known| known.cancellable)
        };
        self.listed
            .iter()
            .flatten()
            .filter_map(|work| match work {
                v2::BackgroundWork::Terminal(terminal)
                    if is_cancellable(&self.terminals, &terminal.terminal_id.0) =>
                {
                    Some(Cancellable::Terminal(terminal.terminal_id.clone()))
                }
                v2::BackgroundWork::ToolCall(call)
                    if is_cancellable(&self.tool_calls, &call.tool_call_id.0) =>
                {
                    Some(Cancellable::ToolCall(call.tool_call_id.clone()))
                }
                v2::BackgroundWork::Terminal(_)
                | v2::BackgroundWork::ToolCall(_)
                | v2::BackgroundWork::Subagent(_)
                | v2::BackgroundWork::Other(_)
                | _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tracked(updates: serde_json::Value) -> Tracked {
        let mut tracked = Tracked::default();
        for update in updates.as_array().unwrap() {
            tracked.note(&serde_json::from_value(update.clone()).unwrap());
        }
        tracked
    }

    #[test]
    fn listed_work_is_named_by_what_its_updates_said() {
        let tracked = tracked(json!([
            {"sessionUpdate": "terminal_update", "terminalId": "t1", "command": "cargo test"},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "Watch files"},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "Watch src"},
            {"sessionUpdate": "subagent_update", "sessionId": "s1", "title": "Helper"},
            {"sessionUpdate": "state_update", "state": "idle", "background": [
                {"type": "terminal", "terminalId": "t1"},
                {"type": "tool_call", "toolCallId": "c1"},
                {"type": "subagent", "sessionId": "s1"},
                {"type": "_cron", "id": "x"},
            ]},
        ]));
        let titled = |kind, title: Option<&str>| BackgroundWork {
            kind,
            title: title.map(str::to_string),
        };
        assert_eq!(
            tracked.background(),
            Background::Reported(vec![
                titled(BackgroundKind::Terminal, Some("cargo test")),
                titled(BackgroundKind::ToolCall, Some("Watch src")),
                titled(BackgroundKind::Subagent, Some("Helper")),
                titled(BackgroundKind::Other, None),
            ])
        );
    }

    #[test]
    fn a_state_without_a_list_does_not_report_background_work() {
        let tracked = tracked(json!([
            {"sessionUpdate": "state_update", "state": "idle", "background": []},
            {"sessionUpdate": "state_update", "state": "idle"},
        ]));
        assert_eq!(tracked.background(), Background::Unreported);
        assert!(!Background::Reported(Vec::new()).is_running());
    }

    #[test]
    fn kept_work_stands_for_as_many_as_it_lists() {
        let terminal = |title: &str| BackgroundWork {
            kind: BackgroundKind::Terminal,
            title: Some(title.to_string()),
        };
        let running = Background::Reported(vec![
            terminal("npm run dev"),
            terminal("cargo test"),
            terminal("npm run dev"),
        ]);
        assert_eq!(
            running.besides(&[terminal("npm run dev")]),
            [terminal("cargo test"), terminal("npm run dev")]
        );
        assert!(
            running
                .besides(&[
                    terminal("npm run dev"),
                    terminal("npm run dev"),
                    terminal("cargo test")
                ])
                .is_empty()
        );
        assert!(Background::Unreported.besides(&[]).is_empty());
    }

    #[test]
    fn only_listed_work_that_advertises_cancel_is_cancellable() {
        let tracked = tracked(json!([
            {"sessionUpdate": "terminal_update", "terminalId": "t1", "capabilities": {"cancel": {}}},
            {"sessionUpdate": "terminal_update", "terminalId": "t2", "capabilities": {"cancel": {}}},
            {"sessionUpdate": "terminal_update", "terminalId": "t2", "capabilities": null},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c1", "capabilities": {"cancel": {}}},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c1", "title": "Watch"},
            {"sessionUpdate": "tool_call_update", "toolCallId": "c2", "capabilities": {"cancel": {}}},
            {"sessionUpdate": "state_update", "state": "idle", "background": [
                {"type": "terminal", "terminalId": "t1"},
                {"type": "terminal", "terminalId": "t2"},
                {"type": "tool_call", "toolCallId": "c1"},
            ]},
        ]));
        assert_eq!(
            tracked.cancellable(),
            [
                Cancellable::Terminal(v2::TerminalId::new("t1")),
                Cancellable::ToolCall(v2::ToolCallId::new("c1")),
            ]
        );
    }
}
