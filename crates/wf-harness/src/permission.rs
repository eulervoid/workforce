//! What an agent asks permission for, and how the answer is given.

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    PermissionOption, PermissionOptionKind, RequestPermissionOutcome, SelectedPermissionOutcome,
    ToolCallUpdateFields, ToolKind,
};
use agent_client_protocol::v2::schema as v2;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How a permission request is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Allow,
    Deny,
}

/// The agent offered no option of the kind that would carry out a [`Permission`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the agent offered no option to {}", match .0 { Permission::Allow => "allow", Permission::Deny => "reject" })]
pub struct MissingOption(pub Permission);

impl Permission {
    /// The outcome that selects the option carrying out this permission. `Cancelled` is not an
    /// answer here: ACP reserves it for a cancelled turn.
    pub(crate) fn answer(
        self,
        options: &[PermissionOption],
    ) -> Result<RequestPermissionOutcome, MissingOption> {
        let chosen = self.choose(options, |option| match option.kind {
            PermissionOptionKind::AllowOnce => Some((Permission::Allow, Lasting::Once)),
            PermissionOptionKind::AllowAlways => Some((Permission::Allow, Lasting::Always)),
            PermissionOptionKind::RejectOnce => Some((Permission::Deny, Lasting::Once)),
            PermissionOptionKind::RejectAlways => Some((Permission::Deny, Lasting::Always)),
            _ => None,
        })?;
        Ok(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(chosen.option_id.clone()),
        ))
    }

    /// [`Permission::answer`] in ACP v2.
    pub(crate) fn answer_v2(
        self,
        options: &[v2::PermissionOption],
    ) -> Result<v2::RequestPermissionOutcome, MissingOption> {
        let chosen = self.choose(options, |option| match option.kind {
            v2::PermissionOptionKind::AllowOnce => Some((Permission::Allow, Lasting::Once)),
            v2::PermissionOptionKind::AllowAlways => Some((Permission::Allow, Lasting::Always)),
            v2::PermissionOptionKind::RejectOnce => Some((Permission::Deny, Lasting::Once)),
            v2::PermissionOptionKind::RejectAlways => Some((Permission::Deny, Lasting::Always)),
            v2::PermissionOptionKind::Other(_) | _ => None,
        })?;
        Ok(v2::RequestPermissionOutcome::Selected(
            v2::SelectedPermissionOutcome::new(chosen.option_id.clone()),
        ))
    }

    /// The option of `options` that carries out this permission, preferring one that holds for
    /// this call alone; `meaning` tells what an option does, if wf knows.
    fn choose<O>(
        self,
        options: &[O],
        meaning: impl Fn(&O) -> Option<(Permission, Lasting)>,
    ) -> Result<&O, MissingOption> {
        [Lasting::Once, Lasting::Always]
            .iter()
            .find_map(|lasting| {
                options
                    .iter()
                    .find(|option| meaning(option) == Some((self, *lasting)))
            })
            .ok_or(MissingOption(self))
    }
}

/// How long an option the agent offers holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lasting {
    Once,
    Always,
}

/// The tool call an agent wants to make, as the harness describes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    /// What sort of call it is, such as `execute`, `edit` or `fetch`, when the harness says.
    pub kind: Option<ToolKind>,
    pub title: String,
    /// The arguments of the call as the harness passes them, such as `{"command": "cargo test"}`.
    pub input: Option<Value>,
}

impl PermissionRequest {
    pub(crate) fn of(fields: &ToolCallUpdateFields) -> Self {
        PermissionRequest {
            kind: fields.kind,
            title: fields
                .title
                .clone()
                .unwrap_or_else(|| "a tool call".to_string()),
            input: fields.raw_input.clone(),
        }
    }

    /// The request of an ACP v2 agent, by its title and what it is about: a tool call, whose
    /// kind and input it may carry, or a command to run.
    pub(crate) fn of_v2(request: &v2::RequestPermissionRequest) -> Self {
        let (kind, input) = match &request.subject {
            Some(v2::RequestPermissionSubject::ToolCall(subject)) => {
                let kind = match &subject.tool_call.kind {
                    MaybeUndefined::Value(kind) => serde_json::to_value(kind)
                        .and_then(serde_json::from_value)
                        .ok(),
                    MaybeUndefined::Undefined | MaybeUndefined::Null => None,
                };
                let input = match &subject.tool_call.raw_input {
                    MaybeUndefined::Value(input) => Some(input.clone()),
                    MaybeUndefined::Undefined | MaybeUndefined::Null => None,
                };
                (kind, input)
            }
            Some(v2::RequestPermissionSubject::Command(subject)) => (
                Some(ToolKind::Execute),
                Some(serde_json::json!({ "command": subject.command })),
            ),
            Some(_) | None => (None, None),
        };
        PermissionRequest {
            kind,
            title: request.title.clone(),
            input,
        }
    }

    /// The id of the tool call an ACP v2 request is about, if it names one.
    pub(crate) fn tool_call_v2(request: &v2::RequestPermissionRequest) -> Option<&str> {
        match &request.subject {
            Some(v2::RequestPermissionSubject::ToolCall(subject)) => {
                Some(&subject.tool_call.tool_call_id.0)
            }
            Some(v2::RequestPermissionSubject::Command(subject)) => {
                subject.tool_call_id.as_ref().map(|id| &*id.0)
            }
            Some(_) | None => None,
        }
    }

    /// The shell command the call runs, when it runs one.
    pub fn command(&self) -> Option<&str> {
        self.input.as_ref()?.get("command")?.as_str()
    }
}

/// Where a program in the sandbox wants to connect to: the name or address of a host, and a port.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Domain {
    host: String,
    port: u16,
}

impl Domain {
    /// `None` when `host` is neither a domain name nor an IP address. The agent chooses it, and it
    /// is shown to the principal, so it holds nothing else. One host has one spelling.
    pub fn new(host: &str, port: u16) -> Option<Self> {
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        let is_address = host.parse::<std::net::IpAddr>().is_ok();
        let is_name = (1..=253).contains(&host.len())
            && host
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || "-_.".contains(letter));
        (is_address || is_name).then_some(Domain { host, port })
    }
}

/// `docs.rs:443`
impl std::fmt::Display for Domain {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Domain { host, port } = self;
        if host.contains(':') {
            write!(formatter, "[{host}]:{port}")
        } else {
            write!(formatter, "{host}:{port}")
        }
    }
}

/// The answer to a permission request, who gave it and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub permission: Permission,
    pub by: Decider,
    pub reason: Option<String>,
}

/// Who answers a permission request: one of the deciders of the machine config, the principal,
/// or the agent's fixed permissions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decider {
    /// The principal, asked because no decider decided.
    Principal,
    /// The agent's fixed permissions, so nobody weighed the request.
    FixedPermissions,
    /// The built-in rules.
    Rules,
    /// A hook, by the program it runs.
    Hook { program: String },
    /// A decision model, by its name.
    Model { model: String },
    /// An agent of the workforce, by its name.
    Agent { agent: String },
}

impl std::fmt::Display for Decider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Decider::Principal => write!(formatter, "the principal"),
            Decider::FixedPermissions => write!(formatter, "the agent's permissions"),
            Decider::Rules => write!(formatter, "rules"),
            Decider::Hook { program } => write!(formatter, "hook {program}"),
            Decider::Model { model } => write!(formatter, "model {model}"),
            Decider::Agent { agent } => write!(formatter, "agent {agent}"),
        }
    }
}

/// Decides what a request of the agent for permission is answered with. The principal may be asked,
/// so it may take a long time; the agent waits meanwhile.
pub trait Permissions: Send + Sync + 'static {
    fn decide(&self, request: PermissionRequest) -> agent_client_protocol::BoxFuture<'_, Decision>;
}

impl Permissions for Permission {
    fn decide(
        &self,
        _request: PermissionRequest,
    ) -> agent_client_protocol::BoxFuture<'_, Decision> {
        let decision = Decision {
            permission: *self,
            by: Decider::FixedPermissions,
            reason: None,
        };
        Box::pin(async move { decision })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_domain_is_a_name_or_an_address_and_has_one_spelling() {
        let shown = |host: &str| Domain::new(host, 443).map(|domain| domain.to_string());
        assert_eq!(shown("Docs.RS.").as_deref(), Some("docs.rs:443"));
        assert_eq!(shown("192.0.2.1").as_deref(), Some("192.0.2.1:443"));
        assert_eq!(shown("[2001:db8::1]").as_deref(), Some("[2001:db8::1]:443"));
        for host in [
            "",
            ".",
            "docs.rs; rm",
            "docs.rs\u{1b}[2J",
            "a:b",
            "docs.rs/x",
        ] {
            assert_eq!(shown(host), None, "{host:?}");
        }
    }

    fn options() -> Vec<PermissionOption> {
        vec![
            PermissionOption::new("always", "Always", PermissionOptionKind::AllowAlways),
            PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            PermissionOption::new("once", "Once", PermissionOptionKind::AllowOnce),
        ]
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "`RequestPermissionOutcome` is non-exhaustive; any outcome but a selection fails the test"
    )]
    fn selected(outcome: RequestPermissionOutcome) -> String {
        match outcome {
            RequestPermissionOutcome::Selected(selected) => selected.option_id.to_string(),
            other => panic!("expected a selection, got {other:?}"),
        }
    }

    #[test]
    fn allow_prefers_once_over_always() {
        assert_eq!(
            selected(Permission::Allow.answer(&options()).unwrap()),
            "once"
        );
    }

    #[test]
    fn deny_picks_a_reject_option() {
        assert_eq!(
            selected(Permission::Deny.answer(&options()).unwrap()),
            "reject"
        );
    }

    #[test]
    fn a_missing_option_is_not_a_cancel() {
        assert_eq!(
            Permission::Deny.answer(&options()[..1]).unwrap_err(),
            MissingOption(Permission::Deny)
        );
    }

    #[test]
    fn a_request_carries_the_kind_title_and_input_of_the_call() {
        let fields = ToolCallUpdateFields::new()
            .kind(ToolKind::Execute)
            .title("Terminal".to_string())
            .raw_input(serde_json::json!({"command": "wf task show k3f7"}));
        let request = PermissionRequest::of(&fields);
        assert_eq!(request.kind, Some(ToolKind::Execute));
        assert_eq!(request.title, "Terminal");
        assert_eq!(request.command(), Some("wf task show k3f7"));
    }
}
