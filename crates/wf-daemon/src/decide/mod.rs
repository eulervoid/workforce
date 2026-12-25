//! The chain of deciders a permission request passes through before the principal is asked.

mod hook;
mod model;
pub mod rules;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use wf_core::id::{SessionId, TaskId, WorkforceId};
use wf_core::inbox::{InboxKind, permission_waits};
use wf_core::name::AgentName;
use wf_harness::{Decider, Decision, Domain, Permission, PermissionRequest, Permissions};

use crate::machine_config::{DeciderConfig, MachineConfig, Notice};
use crate::permissions::Held;

/// What an agent asks to do.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// To make a tool call, as its harness asks.
    Tool(PermissionRequest),
    /// To connect to a domain the sandbox does not list, as the sandbox command asks.
    Domain(Domain),
}

impl Asked {
    /// What the principal reads after "asks to".
    fn title(&self) -> String {
        match self {
            Asked::Tool(tool) => tool.title.clone(),
            Asked::Domain(domain) => format!("connect to {domain}"),
        }
    }
}

/// What every decider is given: what is asked and what it is part of. Hooks get it as JSON on stdin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeciderRequest {
    #[serde(flatten)]
    pub header: HookHeader,
    pub workforce: String,
    pub item: ItemContext,
    pub session: String,
    pub agent: AgentContext,
    /// Where the session works.
    pub directory: PathBuf,
    /// `tool` or `domain`.
    #[serde(flatten)]
    pub asked: Asked,
    pub guidance: Option<String>,
}

/// Which hook a request is for and the version of its format. Only the current one can be made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookHeader {
    /// Always `permission`, so a program that serves several hooks can tell them apart.
    hook: String,
    version: u32,
}

impl Default for HookHeader {
    fn default() -> Self {
        HookHeader {
            hook: "permission".to_string(),
            version: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemContext {
    pub id: String,
    pub title: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentContext {
    pub name: String,
    pub capabilities: Vec<String>,
}

/// What one decider made of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Decided {
        permission: Permission,
        reason: Option<String>,
    },
    /// Left to the next decider, and why: it said `ask`, failed or is not sure.
    Passed { why: String },
}

/// How a request went through the chain: the decision, if a decider made one, and why each
/// decider before it passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainResult {
    pub decision: Option<Decision>,
    /// `(decider, why)` for every decider that passed.
    pub passed: Vec<(Decider, String)>,
}

/// Asks the agents that decide, which only the daemon can run.
pub trait AgentDeciders: Send + Sync {
    fn ask<'a>(
        &'a self,
        agent: &'a AgentName,
        turns: u32,
        request: &'a DeciderRequest,
    ) -> wf_harness::BoxFuture<'a, Outcome>;
}

/// Runs the deciders in order until one decides. Agent deciders pass on without `agents`.
pub async fn run_chain(
    deciders: &[DeciderConfig],
    request: &DeciderRequest,
    agents: Option<&dyn AgentDeciders>,
) -> ChainResult {
    let mut passed = Vec::new();
    for decider in deciders {
        let outcome = ask(decider, request, agents).await;
        match outcome {
            Outcome::Decided { permission, reason } => {
                return ChainResult {
                    decision: Some(Decision {
                        permission,
                        by: decider.decider(),
                        reason,
                    }),
                    passed,
                };
            }
            Outcome::Passed { why } => passed.push((decider.decider(), why)),
        }
    }
    ChainResult {
        decision: None,
        passed,
    }
}

async fn ask(
    decider: &DeciderConfig,
    request: &DeciderRequest,
    agents: Option<&dyn AgentDeciders>,
) -> Outcome {
    match decider {
        DeciderConfig::Rules {} => {
            let allowed = match &request.asked {
                Asked::Tool(tool) => rules::allows(tool),
                Asked::Domain(_) => None,
            };
            match allowed {
                Some(reason) => Outcome::Decided {
                    permission: Permission::Allow,
                    reason: Some(reason),
                },
                None => Outcome::Passed {
                    why: "no rule covers it".to_string(),
                },
            }
        }
        DeciderConfig::Hook { command, timeout } => hook::ask(command, *timeout, request).await,
        DeciderConfig::Model {
            url,
            model,
            api_key_env,
            question,
            timeout,
        } => {
            model::ModelDecider {
                url,
                model,
                api_key_env,
                question: *question,
                timeout: *timeout,
            }
            .ask(request)
            .await
        }
        DeciderConfig::Agent { agent, turns } => match agents {
            Some(agents) => agents.ask(agent, *turns, request).await,
            None => Outcome::Passed {
                why: "an agent decides only in the daemon".to_string(),
            },
        },
    }
}

/// The answer of a hook, an agent or a model, as JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Allow,
    Deny,
    Ask,
}

#[derive(Debug, Deserialize)]
struct AnswerLine {
    permission: Answer,
    reason: Option<String>,
}

/// Reads `{"permission": "allow" | "deny" | "ask", "reason": ...}`.
pub(crate) fn read_answer(text: &str) -> Outcome {
    match serde_json::from_str::<AnswerLine>(text.trim()) {
        Ok(AnswerLine {
            permission: Answer::Allow,
            reason,
        }) => Outcome::Decided {
            permission: Permission::Allow,
            reason,
        },
        Ok(AnswerLine {
            permission: Answer::Deny,
            reason,
        }) => Outcome::Decided {
            permission: Permission::Deny,
            reason,
        },
        Ok(AnswerLine {
            permission: Answer::Ask,
            reason,
        }) => Outcome::Passed {
            why: reason.unwrap_or_else(|| "it asks".to_string()),
        },
        Err(error) => Outcome::Passed {
            why: format!("its answer does not parse: {error}"),
        },
    }
}

/// Answers the requests of a session whose agent asks: the deciders of the machine config in
/// their order, then the principal, through `wf inbox` and `wf session allow|deny`.
pub(crate) struct Deciding {
    pub(crate) held: Arc<Held>,
    pub(crate) workforce: WorkforceId,
    pub(crate) item: TaskId,
    pub(crate) session: SessionId,
    /// The config is read for each request, so changes apply without restarting the daemon.
    pub(crate) machine_config: Option<PathBuf>,
    /// Has the notify command for when the config cannot be read.
    pub(crate) notifications: Arc<crate::notify::Notifications>,
    /// Everything of the request but what is asked, which is filled in for each.
    pub(crate) context: DeciderRequest,
    pub(crate) agents: crate::judges::WorkforceJudges,
}

impl Permissions for Deciding {
    fn decide(&self, tool: PermissionRequest) -> wf_harness::BoxFuture<'_, Decision> {
        self.decide_on(Asked::Tool(tool))
    }
}

impl Deciding {
    pub(crate) fn decide_on(&self, asked: Asked) -> wf_harness::BoxFuture<'_, Decision> {
        Box::pin(async move {
            let config = match &self.machine_config {
                Some(path) => MachineConfig::load(path),
                None => Ok(MachineConfig::default()),
            };
            let title = asked.title();
            let notify = match &config {
                Ok(config) => config.notify.clone(),
                Err(_) => self.notifications.last_config().unwrap_or_default(),
            };
            let (result, broken) = match config {
                Ok(config) => {
                    let request = DeciderRequest {
                        asked,
                        guidance: config.permissions.guidance.clone(),
                        ..self.context.clone()
                    };
                    (
                        run_chain(&config.permissions.deciders, &request, Some(&self.agents)).await,
                        None,
                    )
                }
                Err(error) => (
                    ChainResult {
                        decision: None,
                        passed: Vec::new(),
                    },
                    Some(error.to_string()),
                ),
            };
            if let Some(decision) = result.decision {
                return decision;
            }
            let mut passed: Vec<String> = result
                .passed
                .into_iter()
                .map(|(decider, why)| format!("{decider}: {why}"))
                .collect();
            if let Some(broken) = broken {
                passed.push(format!("the machine config is broken: {broken}"));
            }
            let answer = self.held.hold(self.workforce, self.session, &title, passed);
            crate::notify::run_command(
                &notify,
                &Notice {
                    kind: InboxKind::Permission,
                    item: Some(self.item.into()),
                    title: self.context.item.title.clone(),
                    what: permission_waits(Some(&self.context.agent.name), &title, self.session),
                },
            );
            Decision {
                permission: answer.await.unwrap_or(Permission::Deny),
                by: Decider::Principal,
                reason: None,
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn request() -> DeciderRequest {
        DeciderRequest {
            header: HookHeader::default(),
            workforce: "w".into(),
            item: ItemContext {
                id: "k3f7".into(),
                title: "t".into(),
                state: "active".into(),
            },
            session: "s".into(),
            agent: AgentContext {
                name: "coder".into(),
                capabilities: vec![],
            },
            directory: std::env::temp_dir(),
            asked: Asked::Tool(PermissionRequest {
                kind: Some(wf_harness::ToolKind::Execute),
                title: "cargo test".into(),
                input: Some(serde_json::json!({"command": "cargo test"})),
            }),
            guidance: None,
        }
    }

    #[test]
    fn request_json_keeps_the_hook_fields_at_the_top_level() {
        let json = serde_json::to_value(request()).unwrap();
        assert_eq!(json["hook"], "permission");
        assert_eq!(json["version"], 1);
        assert_eq!(json["tool"]["kind"], "execute");
        assert_eq!(
            serde_json::from_value::<DeciderRequest>(json).unwrap(),
            request()
        );

        let domain = DeciderRequest {
            asked: Asked::Domain(Domain::new("docs.rs", 443).unwrap()),
            ..request()
        };
        let json = serde_json::to_value(&domain).unwrap();
        assert_eq!(
            json["domain"],
            serde_json::json!({"host": "docs.rs", "port": 443})
        );
        assert!(json.get("tool").is_none());
        assert_eq!(
            serde_json::from_value::<DeciderRequest>(json).unwrap(),
            domain
        );
    }

    #[test]
    fn answers_are_json() {
        assert_eq!(
            read_answer(r#"{"permission": "allow", "reason": "reads only"}"#),
            Outcome::Decided {
                permission: Permission::Allow,
                reason: Some("reads only".into())
            }
        );
        assert_eq!(
            read_answer(r#"{"permission": "deny", "later": "fields are ignored"}"#),
            Outcome::Decided {
                permission: Permission::Deny,
                reason: None
            }
        );
        assert!(matches!(
            read_answer(r#"{"permission": "ask"}"#),
            Outcome::Passed { .. }
        ));
        assert!(matches!(read_answer("allow"), Outcome::Passed { .. }));
    }
}
