//! The config of this machine, `$XDG_CONFIG_HOME/workforce/config.toml`: what only makes sense
//! here, such as programs to run and model APIs to call. It is never part of the signed policy,
//! because policy that syncs must not make other machines run programs or call paid APIs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use bytesize::ByteSize;
use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;
use wf_core::autonomy::PermissionMode;
use wf_core::continuation::ContinueWithin;
use wf_core::id::{HashId, ItemId};
use wf_core::inbox::InboxKind;
use wf_core::name::{AgentName, HarnessName};
use wf_core::policy::CheckConfig;
use wf_harness::{Decider, KnownHarness, Protocol};
use wf_scrub::KnownValue;
use wf_vcs::CommitSigning;

/// Why the machine config cannot be read. Each says all it knows in its own message, without
/// a source, so that a chain of errors says it once.
#[derive(Debug, thiserror::Error)]
pub enum MachineConfigError {
    #[error("{path}: {error}")]
    Read {
        path: PathBuf,
        error: std::io::Error,
    },
    /// The text is not TOML, or not a config: `line` is where, from 1, and `problem` what, such
    /// as the key that is not known.
    #[error("{path}:{line}: {problem}")]
    Parse {
        path: PathBuf,
        line: usize,
        problem: String,
    },
    #[error("{path}: {problem}")]
    Invalid { path: PathBuf, problem: String },
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineConfig {
    #[serde(default)]
    pub permissions: PermissionsConfig,
    #[serde(default)]
    pub sandbox: SandboxConfig,
    #[serde(default)]
    pub commits: CommitsConfig,
    #[serde(default)]
    pub environment: EnvironmentConfig,
    /// What one agent gets on this machine, on top of what every agent gets.
    #[serde(rename = "agent", default)]
    pub agents: BTreeMap<AgentName, AgentConfig>,
    #[serde(default)]
    pub notify: NotifyConfig,
    /// Without it, the daemon deletes no cache.
    pub storage: Option<StorageConfig>,
    #[serde(default)]
    pub check: CheckRunConfig,
    /// Without it, an agent starts in a new repository as wf made it.
    pub prepare: Option<PrepareConfig>,
    #[serde(default)]
    pub acp: AcpConfig,
    #[serde(default)]
    pub continue_within: ContinueWithinConfig,
    #[serde(default)]
    pub scrub: ScrubConfig,
    /// `[theme]` is the CLI's: the daemon accepts it and reads nothing from it.
    #[serde(default)]
    theme: serde::de::IgnoredAny,
}

/// How wf speaks to the harnesses on this machine: `[acp]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AcpConfig {
    /// The highest version of ACP to speak to every harness: with `"v2"`, the default, an agent
    /// that offers only v1 is spoken to in v1.
    pub protocol: Protocol,
    /// What one harness is spoken to in instead, `[acp.harness.<name>]`: one whose v2 misbehaves
    /// goes back to v1 without holding back the others.
    pub harness: BTreeMap<HarnessName, HarnessAcpConfig>,
}

/// How wf speaks to one harness: `[acp.harness.<name>]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessAcpConfig {
    /// The highest version of ACP to speak to it, instead of `[acp] protocol`.
    pub protocol: Protocol,
}

impl AcpConfig {
    /// The highest version of ACP to speak to `harness`.
    pub fn protocol_of(&self, harness: &HarnessName) -> Protocol {
        self.harness
            .get(harness)
            .map_or(self.protocol, |own| own.protocol)
    }
}

/// How long after the agent last sent something a conversation is continued when its work came
/// back, by harness: `[continue_within]`. It depends on how long the harness's provider keeps the
/// conversation in its prompt cache, and so on how this machine is logged in to it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(transparent)]
pub struct ContinueWithinConfig(BTreeMap<HarnessName, ContinueWithin>);

impl ContinueWithinConfig {
    /// What the config says for `harness`, or else its default: a little under the lifetime of the
    /// cache where it is known.
    pub fn of(&self, harness: &HarnessName) -> ContinueWithin {
        let minutes = |minutes: u64| ContinueWithin::For(Duration::from_secs(minutes * 60));
        self.0.get(harness).copied().unwrap_or_else(|| {
            match KnownHarness::from_name(harness.as_str()) {
                Some(KnownHarness::ClaudeCode) => minutes(55),
                Some(KnownHarness::Codex) => minutes(25),
                Some(KnownHarness::Opencode | KnownHarness::GeminiCli) | None => {
                    ContinueWithin::Never
                }
            }
        })
    }
}

/// What is scrubbed from transcripts and from what agents write, on top of the known forms:
/// `[scrub]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ScrubConfig {
    #[serde(rename = "pattern")]
    pub patterns: Vec<ScrubPatternConfig>,
    /// What stays: whatever one of these matches from its start to its end.
    pub exceptions: Vec<RegexConfig>,
}

/// One more form of what is scrubbed: `[[scrub.pattern]]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrubPatternConfig {
    /// What it is, as the text says in its place, in capitals: `[CUSTOMER_NUMBER]` for
    /// `customer number`.
    pub kind: String,
    /// Matches what is scrubbed, or has it as its first group.
    pub regex: RegexConfig,
}

/// A regex, compiled as the config is read, so that a broken one is refused by its line.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "String")]
pub struct RegexConfig(pub Regex);

impl TryFrom<String> for RegexConfig {
    type Error = regex::Error;

    fn try_from(text: String) -> Result<Self, regex::Error> {
        Regex::new(&text).map(Self)
    }
}

impl PartialEq for RegexConfig {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

/// How the checks of the policy run on this machine: `[check]`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckRunConfig {
    /// The longest a check runs here, whatever its timeout in the policy, such as `"10m"`.
    #[serde(default, with = "humantime_serde::option")]
    pub max_timeout: Option<Duration>,
}

impl CheckRunConfig {
    /// How long `check` may run on this machine.
    pub fn timeout(&self, check: &CheckConfig) -> Duration {
        self.max_timeout
            .map_or(check.timeout, |max| max.min(check.timeout))
    }
}

/// The command that prepares a new agent repository before its agent starts, such as by copying a
/// build cache into it: `[prepare]`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrepareConfig {
    /// The program and its arguments, run without a shell in the repository.
    pub run: Vec<String>,
    /// The longest it runs, such as `"10m"`.
    #[serde(default = "PrepareConfig::default_timeout", with = "humantime_serde")]
    pub timeout: Duration,
}

impl PrepareConfig {
    fn default_timeout() -> Duration {
        Duration::from_secs(10 * 60)
    }
}

/// How much disk the caches in the agent repositories of each workforce may take on this machine.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    /// Over it, the daemon deletes the caches of the least recently used agent repositories, such as
    /// `"20GB"`.
    pub budget: ByteSize,
    /// The paths inside an agent repository that can be rebuilt, such as `["target"]`.
    pub caches: Vec<PathBuf>,
}

impl StorageConfig {
    /// A cache must stay inside its repository, so that deleting it never deletes anything else.
    fn check(&self) -> Result<(), String> {
        for cache in &self.caches {
            let inside = cache.components().next().is_some()
                && cache
                    .components()
                    .all(|component| matches!(component, Component::Normal(_)));
            if !inside {
                return Err(format!(
                    "`{}` under `[storage]` is not a path inside an agent repository",
                    cache.display()
                ));
            }
            // Deleting it would delete commits, or the repository itself.
            if cache
                .components()
                .any(|component| component.as_os_str() == ".git")
            {
                return Err(format!(
                    "`{}` under `[storage]` is in `.git`, which is no cache",
                    cache.display()
                ));
            }
        }
        Ok(())
    }
}

/// The variables an agent gets besides the ones wf sets: a few that every program expects, such
/// as `HOME` and `PATH`, and those named here. Nothing else of the daemon's environment reaches it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvironmentConfig {
    /// Variables of the daemon's environment passed on, when they are set.
    #[serde(default)]
    pub inherit: Vec<String>,
    /// Variables set to these values. `~` and `$NAME` are expanded from the daemon's environment
    /// when the config is read, and `$$` is a `$`. A relative path is relative to the directory
    /// the agent runs in.
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    /// Which of these variables hold no secret. The values of the others are scrubbed from
    /// transcripts and from what agents write.
    #[serde(default)]
    pub not_secret: BTreeSet<String>,
}

/// What this machine gives one agent, on top of what it gives every agent.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    #[serde(default)]
    pub environment: EnvironmentConfig,
    /// More that Fence allows the agent.
    #[serde(default)]
    pub sandbox: FenceConfig,
}

/// How the principal is told that something new waits on them.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotifyConfig {
    /// The program and its arguments, run without a shell once for each new entry of the inbox.
    /// `{kind}`, `{item}`, `{title}` and `{what}` in an argument are replaced as `wf inbox` says
    /// them. No command, no notifications.
    pub command: Option<Vec<String>>,
}

/// What an entry of the inbox says, there and in a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: InboxKind,
    /// None for what is wrong with the machine, a push or the target.
    pub item: Option<ItemId>,
    pub title: String,
    pub what: String,
}

impl NotifyConfig {
    /// The command for `notice`, with its placeholders replaced; `None` without a command.
    pub fn command_for(&self, notice: &Notice) -> Option<Vec<String>> {
        let command = self.command.as_ref()?;
        Some(
            command
                .iter()
                .map(|argument| fill_placeholders(argument, notice))
                .collect(),
        )
    }
}

/// Replaces the placeholders of `argument` in one pass, so that a title that says `{what}` stays
/// as it is.
fn fill_placeholders(argument: &str, notice: &Notice) -> String {
    let item = notice.item.map_or_else(String::new, |item| item.short());
    let mut filled = String::with_capacity(argument.len());
    let mut rest = argument;
    while let Some(start) = rest.find('{') {
        filled.push_str(&rest[..start]);
        rest = &rest[start..];
        let value = [
            ("{kind}", notice.kind.as_str()),
            ("{item}", item.as_str()),
            ("{title}", notice.title.as_str()),
            ("{what}", notice.what.as_str()),
        ]
        .into_iter()
        .find(|(placeholder, _)| rest.starts_with(placeholder));
        match value {
            Some((placeholder, value)) => {
                filled.push_str(value);
                rest = &rest[placeholder.len()..];
            }
            None => {
                filled.push('{');
                rest = &rest[1..];
            }
        }
    }
    filled.push_str(rest);
    filled
}

/// How commits are signed on this machine.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitsConfig {
    #[serde(default)]
    pub agent_signing: AgentSigningConfig,
    #[serde(default)]
    pub merge_signing: MergeSigningConfig,
}

/// Whether agents sign their commits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSigningConfig {
    /// Never, so that an agent never waits for a key the principal has to unlock or approve.
    #[default]
    Unsigned,
    /// As the git config says, as for the principal's own commits.
    AsConfigured,
}

/// Who signs the merge commit that brings approved work into the target.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeSigningConfig {
    /// As the git config says: the principal, with their own key, when it signs commits.
    #[default]
    AsConfigured,
    /// Nobody.
    Unsigned,
    /// The device of the daemon, with its key: `wf device allowed-signers` lets git check it.
    Device,
}

impl AgentSigningConfig {
    pub fn signing(self) -> CommitSigning {
        match self {
            AgentSigningConfig::Unsigned => CommitSigning::Unsigned,
            AgentSigningConfig::AsConfigured => CommitSigning::AsConfigured,
        }
    }
}

/// How agents are isolated on this machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[serde(try_from = "SandboxTable")]
pub enum SandboxConfig {
    Fence(FenceConfig),
    /// Agents run with the privileges of the daemon, so an agent that is allowed everything is
    /// asked instead.
    Off {},
    /// Agents run without Fence in a sandbox around the whole machine, such as a container or a
    /// virtual machine, so an agent that is allowed everything is not asked.
    External {},
}

/// `[sandbox]` as it is written: one table whose `kind`, `"fence"` unless it says otherwise,
/// decides which of the other keys it may have. Read as a plain struct rather than as an enum
/// tagged by `kind`, so that an unknown key is refused by its name and line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SandboxTable {
    #[serde(default)]
    kind: SandboxKind,
    allow_write: Option<Vec<PathBuf>>,
    allow_domains: Option<Vec<String>>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SandboxKind {
    #[default]
    Fence,
    Off,
    External,
}

impl TryFrom<SandboxTable> for SandboxConfig {
    type Error = String;

    fn try_from(table: SandboxTable) -> Result<Self, String> {
        let SandboxTable {
            kind,
            allow_write,
            allow_domains,
        } = table;
        let (kind, name) = match kind {
            SandboxKind::Fence => {
                return Ok(SandboxConfig::Fence(FenceConfig {
                    allow_write: allow_write.unwrap_or_default(),
                    allow_domains: allow_domains.unwrap_or_default(),
                }));
            }
            SandboxKind::Off => (SandboxConfig::Off {}, "off"),
            SandboxKind::External => (SandboxConfig::External {}, "external"),
        };
        let added = [
            ("allow_write", allow_write.is_some()),
            ("allow_domains", allow_domains.is_some()),
        ];
        match added.into_iter().find(|(_, given)| *given) {
            Some((key, _)) => Err(format!(
                "`{key}` adds to what Fence allows, but with `kind = \"{name}\"` agents do not run in Fence"
            )),
            None => Ok(kind),
        }
    }
}

impl Default for SandboxConfig {
    fn default() -> Self {
        SandboxConfig::Fence(FenceConfig::default())
    }
}

impl SandboxConfig {
    /// What the permission mode of an agent amounts to here: allowing everything is only safe
    /// inside a sandbox.
    pub fn permissions(&self, mode: PermissionMode) -> PermissionMode {
        match (self, mode) {
            (SandboxConfig::Off {}, PermissionMode::Allow) => PermissionMode::Ask,
            (SandboxConfig::Off {}, PermissionMode::Ask | PermissionMode::Deny)
            | (SandboxConfig::Fence(_) | SandboxConfig::External {}, _) => mode,
        }
    }
}

/// Runs agents in [Fence](https://github.com/fencesandbox/fence), which has to be installed. An
/// agent may write in its repository and where it needs to commit and talk to the daemon, and
/// reach the model APIs and package registries of Fence's `code` template; everything else is
/// denied. What this adds is on top of that, except for wf's keys and config and git's config and
/// hooks, which the sandbox always denies.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FenceConfig {
    /// More paths the agent may write to, expanded as the values of `[environment.set]`.
    #[serde(default)]
    pub allow_write: Vec<PathBuf>,
    /// More domains the agent may reach, such as `*.example.com`.
    #[serde(default)]
    pub allow_domains: Vec<String>,
}

/// How the permission requests of agents that ask are decided on this machine.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsConfig {
    /// What may and may not be done, in words, for deciders that read: models and agents.
    pub guidance: Option<String>,
    /// Asked in this order; what all of them pass on goes to the principal.
    #[serde(rename = "decider", default = "default_deciders")]
    pub deciders: Vec<DeciderConfig>,
}

impl Default for PermissionsConfig {
    fn default() -> Self {
        PermissionsConfig {
            guidance: None,
            deciders: default_deciders(),
        }
    }
}

fn default_deciders() -> Vec<DeciderConfig> {
    vec![DeciderConfig::Rules {}]
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "DeciderTable")]
pub enum DeciderConfig {
    /// The built-in rules.
    Rules {},
    /// A program that gets the request as JSON on stdin and prints its answer as JSON.
    Hook {
        /// The program and its arguments, run without a shell.
        command: Vec<String>,
        timeout: Duration,
    },
    /// A decision model behind the System One API.
    Model {
        url: Url,
        model: String,
        /// The environment variable that holds the API key.
        api_key_env: String,
        question: QuestionConfig,
        timeout: Duration,
    },
    /// An agent of the workforce that the daemon keeps a session of.
    Agent {
        agent: AgentName,
        /// Prompts before its session is replaced, so its context stays small.
        turns: u32,
    },
}

/// A `[[permissions.decider]]` as it is written: one table whose `kind` decides which of the
/// other keys it needs and may have. Read as a plain struct rather than as an enum tagged by
/// `kind`, so that an unknown key is refused by its name and line.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeciderTable {
    kind: DeciderKind,
    command: Option<Vec<String>>,
    #[serde(default, with = "humantime_serde::option")]
    timeout: Option<Duration>,
    url: Option<Url>,
    model: Option<String>,
    api_key_env: Option<String>,
    question: Option<QuestionConfig>,
    agent: Option<AgentName>,
    turns: Option<u32>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeciderKind {
    Rules,
    Hook,
    Model,
    Agent,
}

impl TryFrom<DeciderTable> for DeciderConfig {
    type Error = String;

    fn try_from(table: DeciderTable) -> Result<Self, String> {
        let DeciderTable {
            kind,
            command,
            timeout,
            url,
            model,
            api_key_env,
            question,
            agent,
            turns,
        } = table;
        let name = match kind {
            DeciderKind::Rules => "rules",
            DeciderKind::Hook => "hook",
            DeciderKind::Model => "model",
            DeciderKind::Agent => "agent",
        };
        let needs = |key: &str| format!("a decider of `kind = \"{name}\"` needs `{key}`");
        // The keys this kind does not take, each with whether it is given.
        let (config, others) = match kind {
            DeciderKind::Rules => (
                DeciderConfig::Rules {},
                vec![
                    ("command", command.is_some()),
                    ("timeout", timeout.is_some()),
                    ("url", url.is_some()),
                    ("model", model.is_some()),
                    ("api_key_env", api_key_env.is_some()),
                    ("question", question.is_some()),
                    ("agent", agent.is_some()),
                    ("turns", turns.is_some()),
                ],
            ),
            DeciderKind::Hook => (
                DeciderConfig::Hook {
                    command: command.ok_or_else(|| needs("command"))?,
                    timeout: timeout.unwrap_or_else(default_timeout),
                },
                vec![
                    ("url", url.is_some()),
                    ("model", model.is_some()),
                    ("api_key_env", api_key_env.is_some()),
                    ("question", question.is_some()),
                    ("agent", agent.is_some()),
                    ("turns", turns.is_some()),
                ],
            ),
            DeciderKind::Model => (
                DeciderConfig::Model {
                    url: url.ok_or_else(|| needs("url"))?,
                    model: model.ok_or_else(|| needs("model"))?,
                    api_key_env: api_key_env.ok_or_else(|| needs("api_key_env"))?,
                    question: question.ok_or_else(|| needs("question"))?,
                    timeout: timeout.unwrap_or_else(default_timeout),
                },
                vec![
                    ("command", command.is_some()),
                    ("agent", agent.is_some()),
                    ("turns", turns.is_some()),
                ],
            ),
            DeciderKind::Agent => (
                DeciderConfig::Agent {
                    agent: agent.ok_or_else(|| needs("agent"))?,
                    turns: turns.unwrap_or_else(default_turns),
                },
                vec![
                    ("command", command.is_some()),
                    ("timeout", timeout.is_some()),
                    ("url", url.is_some()),
                    ("model", model.is_some()),
                    ("api_key_env", api_key_env.is_some()),
                    ("question", question.is_some()),
                ],
            ),
        };
        match others.into_iter().find(|(_, given)| *given) {
            Some((key, _)) => Err(format!(
                "`{key}` is not a key of a decider of `kind = \"{name}\"`"
            )),
            None => Ok(config),
        }
    }
}

impl DeciderConfig {
    /// Who decides, as transcripts and the inbox name it.
    pub fn decider(&self) -> Decider {
        match self {
            DeciderConfig::Rules {} => Decider::Rules,
            DeciderConfig::Hook { command, .. } => Decider::Hook {
                program: command.first().cloned().unwrap_or_default(),
            },
            DeciderConfig::Model { model, .. } => Decider::Model {
                model: model.clone(),
            },
            DeciderConfig::Agent { agent, .. } => Decider::Agent {
                agent: agent.to_string(),
            },
        }
    }
}

/// What a decision model is asked, and how its answer becomes a decision.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum QuestionConfig {
    /// Whether the call should be allowed, as a probability: allow above `allow_above`, deny below
    /// `deny_below`, pass on in between.
    Noul { allow_above: f64, deny_below: f64 },
    /// Which of allow, deny and ask fits, taken when its confidence is at least `min_confidence`.
    Choice { min_confidence: f64 },
}

fn default_turns() -> u32 {
    50
}

fn default_timeout() -> Duration {
    Duration::from_secs(20)
}

impl MachineConfig {
    /// `$XDG_CONFIG_HOME/workforce/config.toml`, falling back to `~/.config/workforce/config.toml`.
    pub fn path_from_env() -> Option<PathBuf> {
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|value| !value.is_empty()) {
            Some(path) => PathBuf::from(path),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        };
        Some(base.join("workforce").join("config.toml"))
    }

    /// Reads the config at `path`; a missing file is the default config.
    pub fn load(path: &Path) -> Result<Self, MachineConfigError> {
        let Some(text) = read(path)? else {
            return Ok(Self::default());
        };
        Self::parse(&text).map_err(|error| match error {
            ParseError::Toml(error) => MachineConfigError::Parse {
                path: path.to_path_buf(),
                line: line_of(&text, &error),
                problem: error.message().to_string(),
            },
            ParseError::Invalid(problem) => MachineConfigError::Invalid {
                path: path.to_path_buf(),
                problem,
            },
        })
    }

    fn parse(text: &str) -> Result<Self, ParseError> {
        Self::parse_in(text, &|name| std::env::var(name).ok())
    }

    /// Parses `text`, expanding the variables of `[environment.set]` and the paths Fence allows
    /// from `variable`.
    fn parse_in(text: &str, variable: &dyn Fn(&str) -> Option<String>) -> Result<Self, ParseError> {
        let mut config: MachineConfig = toml::from_str(text).map_err(ParseError::Toml)?;
        for decider in &config.permissions.deciders {
            decider.check().map_err(ParseError::Invalid)?;
        }
        if config.notify.command.as_ref().is_some_and(Vec::is_empty) {
            return Err(ParseError::Invalid(
                "`command` under `[notify]` needs a program".to_string(),
            ));
        }
        if config
            .prepare
            .as_ref()
            .is_some_and(|prepare| prepare.run.is_empty())
        {
            return Err(ParseError::Invalid(
                "`run` under `[prepare]` needs a program".to_string(),
            ));
        }
        if let Some(storage) = &config.storage {
            storage.check().map_err(ParseError::Invalid)?;
        }
        for pattern in &config.scrub.patterns {
            if !pattern.kind.contains(char::is_alphanumeric)
                || pattern.kind.contains(['[', ']', '\n'])
            {
                return Err(ParseError::Invalid(format!(
                    "`kind` under `[[scrub.pattern]]` needs a name without brackets, not `{}`",
                    pattern.kind
                )));
            }
        }
        config
            .environment
            .check()
            .map_err(|problem| ParseError::Invalid(format!("[environment]: {problem}")))?;
        for (agent, agent_config) in &config.agents {
            agent_config.environment.check().map_err(|problem| {
                ParseError::Invalid(format!("[agent.{agent}.environment]: {problem}"))
            })?;
            match &config.sandbox {
                SandboxConfig::Off {} | SandboxConfig::External {}
                    if agent_config.sandbox != FenceConfig::default() =>
                {
                    return Err(ParseError::Invalid(format!(
                        "[agent.{agent}.sandbox] adds to what Fence allows, but agents do not run in Fence"
                    )));
                }
                SandboxConfig::Off {} | SandboxConfig::External {} | SandboxConfig::Fence(_) => {}
            }
        }
        config.environment.expand(variable)?;
        if let SandboxConfig::Fence(fence) = &mut config.sandbox {
            fence.expand(variable)?;
        }
        for agent_config in config.agents.values_mut() {
            agent_config.environment.expand(variable)?;
            agent_config.sandbox.expand(variable)?;
        }
        Ok(config)
    }

    /// What `agent` gets in its environment: what every agent gets, and what it gets on top,
    /// which wins where both set a variable.
    pub fn environment_of(&self, agent: &AgentName) -> EnvironmentConfig {
        let mut environment = self.environment.clone();
        if let Some(own) = self.agents.get(agent) {
            environment
                .inherit
                .extend(own.environment.inherit.iter().cloned());
            environment.set.extend(own.environment.set.clone());
            environment
                .not_secret
                .extend(own.environment.not_secret.iter().cloned());
        }
        environment
    }

    /// The values of the variables that agents on this machine get, except those marked as no
    /// secret, with what is inherited from `variable`. Of all agents, as what one was given is as
    /// secret in the transcript of another.
    pub fn secrets(&self, variable: &dyn Fn(&str) -> Option<String>) -> Vec<KnownValue> {
        let environments = std::iter::once(self.environment.clone())
            .chain(self.agents.keys().map(|agent| self.environment_of(agent)));
        let mut secrets = Vec::new();
        for environment in environments {
            for name in environment.names() {
                if environment.not_secret.contains(name) {
                    continue;
                }
                let value = environment
                    .set
                    .get(name)
                    .cloned()
                    .or_else(|| variable(name));
                if let Some(value) = value {
                    let secret = KnownValue {
                        kind: name.clone(),
                        value,
                    };
                    if !secrets.contains(&secret) {
                        secrets.push(secret);
                    }
                }
            }
        }
        secrets
    }

    /// The sandbox `agent` runs in: what Fence allows every agent, and what it allows the agent.
    pub fn sandbox_of(&self, agent: &AgentName) -> SandboxConfig {
        match (&self.sandbox, self.agents.get(agent)) {
            (SandboxConfig::Fence(fence), Some(own)) => {
                let mut fence = fence.clone();
                fence
                    .allow_write
                    .extend(own.sandbox.allow_write.iter().cloned());
                fence
                    .allow_domains
                    .extend(own.sandbox.allow_domains.iter().cloned());
                SandboxConfig::Fence(fence)
            }
            (sandbox, _) => sandbox.clone(),
        }
    }
}

/// Whether wf sets the variable `name` itself, so that the config must not.
fn set_by_wf(name: &str) -> bool {
    name == "PATH" || name.starts_with("WF_") || wf_vcs::config::is_set_by_wf(name)
}

/// `text` with `~` and `$NAME` expanded from `variable`; a variable that is not set is an error.
fn expand(text: &str, variable: &dyn Fn(&str) -> Option<String>) -> Result<String, ParseError> {
    shellexpand::full_with_context(
        text,
        || variable("HOME"),
        |name| {
            variable(name)
                .map(Some)
                .ok_or(std::env::VarError::NotPresent)
        },
    )
    .map(|expanded| expanded.into_owned())
    .map_err(|error| ParseError::Invalid(format!("`{text}`: {error}")))
}

impl EnvironmentConfig {
    /// The variables it inherits or sets.
    fn names(&self) -> impl Iterator<Item = &String> {
        self.inherit.iter().chain(self.set.keys())
    }

    fn check(&self) -> Result<(), String> {
        for name in self.names() {
            if name.is_empty() || name.contains(['=', '\0']) {
                return Err(format!("`{name}` is not a variable name"));
            }
            if set_by_wf(name) {
                return Err(format!("wf sets `{name}` itself"));
            }
        }
        Ok(())
    }

    fn expand(&mut self, variable: &dyn Fn(&str) -> Option<String>) -> Result<(), ParseError> {
        for value in self.set.values_mut() {
            *value = expand(value, variable)?;
        }
        Ok(())
    }
}

impl FenceConfig {
    fn expand(&mut self, variable: &dyn Fn(&str) -> Option<String>) -> Result<(), ParseError> {
        for path in &mut self.allow_write {
            if let Some(text) = path.to_str() {
                *path = PathBuf::from(expand(text, variable)?);
            }
        }
        Ok(())
    }
}

/// The text of the config at `path`, or `None` when there is no file.
fn read(path: &Path) -> Result<Option<String>, MachineConfigError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(MachineConfigError::Read {
            path: path.to_path_buf(),
            error,
        }),
    }
}

/// The line of `text`, from 1, where `error` is.
fn line_of(text: &str, error: &toml::de::Error) -> usize {
    let start = error.span().map_or(0, |span| span.start).min(text.len());
    text.as_bytes()[..start]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

enum ParseError {
    Toml(toml::de::Error),
    Invalid(String),
}

impl DeciderConfig {
    fn check(&self) -> Result<(), String> {
        let probability = |value: f64| (0.0..=1.0).contains(&value);
        match self {
            DeciderConfig::Rules {} | DeciderConfig::Agent { .. } => Ok(()),
            DeciderConfig::Hook { command, .. } if command.is_empty() => {
                Err("a hook needs a command".to_string())
            }
            DeciderConfig::Hook { .. } => Ok(()),
            DeciderConfig::Model { question, .. } => match *question {
                QuestionConfig::Noul {
                    allow_above,
                    deny_below,
                } if !probability(allow_above) || !probability(deny_below) => {
                    Err("`allow_above` and `deny_below` are probabilities, from 0 to 1".to_string())
                }
                QuestionConfig::Noul {
                    allow_above,
                    deny_below,
                } if deny_below >= allow_above => {
                    Err("`deny_below` must be lower than `allow_above`".to_string())
                }
                QuestionConfig::Noul { .. } => Ok(()),
                QuestionConfig::Choice { min_confidence } if !probability(min_confidence) => {
                    Err("`min_confidence` is a probability, from 0 to 1".to_string())
                }
                QuestionConfig::Choice { .. } => Ok(()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_config_asks_the_rules_and_then_the_principal() {
        assert_eq!(
            MachineConfig::parse("").ok().unwrap().permissions.deciders,
            [DeciderConfig::Rules {}]
        );
    }

    #[test]
    fn agents_run_in_fence_unless_the_sandbox_is_off() {
        let default = MachineConfig::parse("").ok().unwrap().sandbox;
        assert_eq!(default, SandboxConfig::Fence(FenceConfig::default()));
        assert_eq!(
            default.permissions(PermissionMode::Allow),
            PermissionMode::Allow
        );

        let text = "[sandbox]\nkind = \"fence\"\nallow_domains = [\"example.com\"]\n";
        let SandboxConfig::Fence(fence) = MachineConfig::parse(text).ok().unwrap().sandbox else {
            panic!("a fence sandbox");
        };
        assert_eq!(fence.allow_domains, ["example.com"]);

        let off = MachineConfig::parse("[sandbox]\nkind = \"off\"\n")
            .ok()
            .unwrap()
            .sandbox;
        assert_eq!(off, SandboxConfig::Off {});
        assert_eq!(off.permissions(PermissionMode::Allow), PermissionMode::Ask);
        assert_eq!(off.permissions(PermissionMode::Deny), PermissionMode::Deny);
        assert!(MachineConfig::parse("[sandbox]\nkind = \"off\"\nallow_domains = []\n").is_err());

        let external = MachineConfig::parse("[sandbox]\nkind = \"external\"\n")
            .ok()
            .unwrap()
            .sandbox;
        assert_eq!(external, SandboxConfig::External {});
        assert_eq!(
            external.permissions(PermissionMode::Allow),
            PermissionMode::Allow
        );
        assert!(
            MachineConfig::parse("[sandbox]\nkind = \"external\"\nallow_write = []\n").is_err()
        );
    }

    #[test]
    fn a_sandbox_without_a_kind_is_fence() {
        let text = "[sandbox]\nallow_write = [\"/opt/cache\"]\n";
        assert_eq!(
            MachineConfig::parse(text).ok().unwrap().sandbox,
            SandboxConfig::Fence(FenceConfig {
                allow_write: vec!["/opt/cache".into()],
                allow_domains: vec![],
            })
        );
    }

    /// The error `text` is refused with, as `wf` and the daemon log print it.
    fn refusal(text: &str) -> String {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        std::fs::write(&path, text).unwrap();
        let error = MachineConfig::load(&path).unwrap_err();
        let chain = crate::explain(&error);
        assert_eq!(chain, error.to_string(), "said once");
        chain
            .strip_prefix(&format!("{}", path.display()))
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_config_that_cannot_be_read_says_the_key_and_its_line_once() {
        assert_eq!(
            refusal("[sandbox]\nkind = \"off\"\nallow_wrte = []\n"),
            ":3: unknown field `allow_wrte`, expected one of `kind`, `allow_write`, `allow_domains`"
        );
        assert_eq!(
            refusal("[acp]\nprotocol = \"v2\"\n\n[sandbox]\nkind = \"off\"\nallow_write = []\n"),
            ":4: `allow_write` adds to what Fence allows, but with `kind = \"off\"` agents do not run in Fence"
        );
        assert_eq!(
            refusal("[[permissions.decider]]\nkind = \"rules\"\nextra = 1\n"),
            ":3: unknown field `extra`, expected one of `kind`, `command`, `timeout`, `url`, `model`, \
             `api_key_env`, `question`, `agent`, `turns`"
        );
        assert_eq!(
            refusal(
                "[[permissions.decider]]\nkind = \"agent\"\nagent = \"judge\"\ncommand = [\"x\"]\n"
            ),
            ":1: `command` is not a key of a decider of `kind = \"agent\"`"
        );
        assert_eq!(
            refusal("[notify]\ncommand = []\n"),
            ": `command` under `[notify]` needs a program"
        );
    }

    #[test]
    fn agents_commit_unsigned_and_merges_are_signed_as_configured_by_default() {
        let default = MachineConfig::parse("").ok().unwrap().commits;
        assert_eq!(default.agent_signing, AgentSigningConfig::Unsigned);
        assert_eq!(default.merge_signing, MergeSigningConfig::AsConfigured);
        let text = "[commits]\nagent_signing = \"as_configured\"\nmerge_signing = \"device\"\n";
        let configured = MachineConfig::parse(text).ok().unwrap().commits;
        assert_eq!(configured.agent_signing, AgentSigningConfig::AsConfigured);
        assert_eq!(configured.merge_signing, MergeSigningConfig::Device);
        assert!(MachineConfig::parse("[commits]\nagent_signing = \"device\"\n").is_err());
        assert!(MachineConfig::parse("[commits]\nagent_signing = \"always\"\n").is_err());
    }

    #[test]
    fn harnesses_are_spoken_to_in_acp_v2_unless_v1_is_chosen_for_all_or_one() {
        let acp = |text| MachineConfig::parse(text).ok().unwrap().acp;
        let codex = HarnessName::new("codex").unwrap();
        let opencode = HarnessName::new("opencode").unwrap();
        assert_eq!(acp("").protocol_of(&codex), Protocol::V2);
        assert_eq!(
            acp("[acp]\nprotocol = \"v1\"\n").protocol_of(&codex),
            Protocol::V1
        );
        let one_back = acp("[acp.harness.codex]\nprotocol = \"v1\"\n");
        assert_eq!(one_back.protocol_of(&codex), Protocol::V1);
        assert_eq!(one_back.protocol_of(&opencode), Protocol::V2);
        let one_ahead = acp("[acp]\nprotocol = \"v1\"\n[acp.harness.codex]\nprotocol = \"v2\"\n");
        assert_eq!(one_ahead.protocol_of(&codex), Protocol::V2);
        assert_eq!(one_ahead.protocol_of(&opencode), Protocol::V1);
        assert!(MachineConfig::parse("[acp]\nprotocol = \"v3\"\n").is_err());
        assert!(MachineConfig::parse("[acp.harness.codex]\n").is_err());
    }

    #[test]
    fn a_harness_continues_within_its_default_unless_the_config_has_an_entry_for_it() {
        let within = |text: &str, harness: &str| {
            let config = MachineConfig::parse(text).ok().unwrap().continue_within;
            config.of(&HarnessName::new(harness).unwrap())
        };
        let minutes = |minutes: u64| ContinueWithin::For(Duration::from_secs(minutes * 60));
        assert_eq!(within("", "claude-code"), minutes(55));
        assert_eq!(within("", "codex"), minutes(25));
        for harness in ["opencode", "gemini-cli", "mine"] {
            assert_eq!(within("", harness), ContinueWithin::Never, "{harness}");
        }
        let config = "[continue_within]\nclaude-code = \"4m\"\ncodex = \"never\"\nmine = \"1h\"\n";
        assert_eq!(within(config, "claude-code"), minutes(4));
        assert_eq!(within(config, "codex"), ContinueWithin::Never);
        assert_eq!(within(config, "mine"), minutes(60));
        assert_eq!(within(config, "gemini-cli"), ContinueWithin::Never);
        assert!(MachineConfig::parse("[continue_within]\ncodex = \"always\"\n").is_err());
    }

    #[test]
    fn a_notify_command_gets_the_entry_in_its_placeholders() {
        assert_eq!(MachineConfig::parse("").ok().unwrap().notify.command, None);
        let item = ItemId::from_bytes([7; 32]);
        let mut notice = Notice {
            kind: InboxKind::Blocker,
            item: Some(item),
            title: "Says {what}".to_string(),
            what: "answer it".to_string(),
        };
        assert_eq!(
            NotifyConfig::default().command_for(&notice),
            None,
            "no command, no notifications"
        );
        let text = r#"
            [notify]
            command = ["notify-send", "wf: {title}", "{kind} on #{item}: {what} {other}"]
        "#;
        let config = MachineConfig::parse(text).ok().unwrap().notify;
        assert_eq!(
            config.command_for(&notice).unwrap(),
            [
                "notify-send",
                "wf: Says {what}",
                &format!("blocker on #{}: answer it {{other}}", item.short())
            ]
        );
        notice.item = None;
        assert_eq!(
            config.command_for(&notice).unwrap()[2],
            "blocker on #: answer it {other}",
            "nothing for what is not of an item"
        );
        assert!(MachineConfig::parse("[notify]\ncommand = []\n").is_err());
        assert!(MachineConfig::parse("[notify]\nshell = \"x\"\n").is_err());
    }

    #[test]
    fn storage_has_a_budget_for_caches_inside_the_agent_repositories() {
        assert_eq!(MachineConfig::parse("").ok().unwrap().storage, None);
        let text = "[storage]\nbudget = \"20GB\"\ncaches = [\"target\", \"web/node_modules\"]\n";
        assert_eq!(
            MachineConfig::parse(text).ok().unwrap().storage,
            Some(StorageConfig {
                budget: ByteSize::gb(20),
                caches: vec!["target".into(), "web/node_modules".into()],
            })
        );
        for text in [
            "[storage]\nbudget = \"20GB\"\ncaches = [\"/tmp/target\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\"../target\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\"target/../..\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\"\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\".git\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\".git/objects\"]",
            "[storage]\nbudget = \"20GB\"\ncaches = [\"vendor/lib/.git\"]",
            "[storage]\nbudget = \"twenty\"\ncaches = [\"target\"]",
            "[storage]\ncaches = [\"target\"]",
        ] {
            assert!(MachineConfig::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn prepare_runs_a_program_for_ten_minutes_unless_it_says_otherwise() {
        assert_eq!(MachineConfig::parse("").ok().unwrap().prepare, None);
        assert_eq!(
            MachineConfig::parse("[prepare]\nrun = [\"cp\", \"-R\", \"a\", \"b\"]\n")
                .ok()
                .unwrap()
                .prepare,
            Some(PrepareConfig {
                run: ["cp", "-R", "a", "b"].map(String::from).to_vec(),
                timeout: Duration::from_secs(10 * 60),
            })
        );
        let quick = MachineConfig::parse("[prepare]\nrun = [\"true\"]\ntimeout = \"30s\"\n");
        assert_eq!(
            quick.ok().unwrap().prepare.unwrap().timeout,
            Duration::from_secs(30)
        );
        for text in ["[prepare]\nrun = []\n", "[prepare]\ntimeout = \"1m\"\n"] {
            assert!(MachineConfig::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_longest_a_check_runs_is_capped_by_the_machine() {
        let check = |timeout: u64| CheckConfig {
            name: wf_core::name::CommandName::new("test").unwrap(),
            run: vec!["true".to_string()],
            timeout: Duration::from_secs(timeout * 60),
        };
        let uncapped = MachineConfig::parse("").ok().unwrap().check;
        assert_eq!(uncapped.timeout(&check(30)), Duration::from_secs(30 * 60));
        let capped = MachineConfig::parse("[check]\nmax_timeout = \"10m\"\n")
            .ok()
            .unwrap()
            .check;
        assert_eq!(capped.timeout(&check(30)), Duration::from_secs(10 * 60));
        assert_eq!(capped.timeout(&check(5)), Duration::from_secs(5 * 60));
        assert!(MachineConfig::parse("[check]\nmax_timeout = \"soon\"\n").is_err());
        assert!(MachineConfig::parse("[check]\ntimeout = \"10m\"\n").is_err());
    }

    #[test]
    fn checks_have_no_sandbox_of_their_own() {
        let Err(ParseError::Toml(error)) =
            MachineConfig::parse("[check]\nsandbox = { kind = \"off\" }\n")
        else {
            panic!("`[check] sandbox` is refused");
        };
        assert!(
            error.message().contains("unknown field `sandbox`"),
            "{error}"
        );
    }

    #[test]
    fn an_agent_gets_the_environment_and_sandbox_of_every_agent_and_its_own() {
        let text = r#"
            [environment]
            inherit = ["ANTHROPIC_API_KEY"]
            set = { CARGO_TARGET_DIR = "~/.cache/target", NOTE = "$$HOME is ${HOME}" }

            [sandbox]
            kind = "fence"
            allow_write = ["$CACHE/target"]

            [agent.coder]
            environment = { inherit = ["SSH_AUTH_SOCK"], set = { CARGO_TARGET_DIR = "target" } }
            sandbox = { allow_domains = ["docs.rs"] }
        "#;
        let variable = |name: &str| match name {
            "HOME" => Some("/home/me".to_string()),
            "CACHE" => Some("/var/cache".to_string()),
            _ => None,
        };
        let config = MachineConfig::parse_in(text, &variable).ok().unwrap();
        let (coder, reviewer) = (
            AgentName::new("coder").unwrap(),
            AgentName::new("reviewer").unwrap(),
        );

        let every = config.environment_of(&reviewer);
        assert_eq!(every.inherit, ["ANTHROPIC_API_KEY"]);
        assert_eq!(every.set["CARGO_TARGET_DIR"], "/home/me/.cache/target");
        assert_eq!(every.set["NOTE"], "$HOME is /home/me");
        let own = config.environment_of(&coder);
        assert_eq!(own.inherit, ["ANTHROPIC_API_KEY", "SSH_AUTH_SOCK"]);
        assert_eq!(own.set["CARGO_TARGET_DIR"], "target");

        let SandboxConfig::Fence(fence) = config.sandbox_of(&coder) else {
            panic!("a fence sandbox");
        };
        assert_eq!(fence.allow_write, [PathBuf::from("/var/cache/target")]);
        assert_eq!(fence.allow_domains, ["docs.rs"]);
        assert_eq!(
            config.sandbox_of(&reviewer),
            SandboxConfig::Fence(FenceConfig {
                allow_write: vec!["/var/cache/target".into()],
                allow_domains: vec![],
            })
        );
    }

    #[test]
    fn bad_environments_are_refused() {
        for text in [
            "[environment]\nset = { PATH = \"/bin\" }",
            "[environment]\ninherit = [\"WF_SESSION\"]",
            "[environment]\nset = { GIT_CONFIG_KEY_0 = \"x\" }",
            "[environment]\nset = { \"A=B\" = \"x\" }",
            "[environment]\nset = { CACHE = \"$NOT_SET_ANYWHERE/x\" }",
            "[environment]\npass = []",
            "[agent.coder.environment]\ninherit = [\"GIT_AUTHOR_NAME\"]",
            "[sandbox]\nkind = \"off\"\n[agent.coder.sandbox]\nallow_write = [\"/x\"]",
            "[agent.coder.sandbox]\nkind = \"off\"",
        ] {
            assert!(MachineConfig::parse_in(text, &|_| None).is_err(), "{text}");
        }
    }

    #[test]
    fn every_example_of_the_guides_is_a_config() {
        let variable = |name: &str| (name == "HOME").then(|| "/home/me".to_string());
        let guides = [
            (
                "machine-config.md",
                include_str!("../../../docs/guide/machine-config.md"),
            ),
            (
                "permissions.md",
                include_str!("../../../docs/guide/permissions.md"),
            ),
        ];
        let mut parsed = 0;
        for (name, guide) in guides {
            for (line, text) in wf_core::testing::toml_examples(guide) {
                if let Err(error) = MachineConfig::parse_in(&text, &variable) {
                    let error = match error {
                        ParseError::Toml(error) => error.to_string(),
                        ParseError::Invalid(problem) => problem,
                    };
                    panic!("the example at {name}:{line} is refused: {error}");
                }
                parsed += 1;
            }
        }
        assert!(parsed > 15, "the examples are found: {parsed}");
    }

    #[test]
    fn deciders_keep_their_order() {
        let text = r#"
            [permissions]
            guidance = "no network"

            [[permissions.decider]]
            kind = "model"
            url = "https://openrouter.ai/api/v1/systemone"
            model = "typesafe/jev-1.13"
            api_key_env = "OPENROUTER_API_KEY"
            question = { noul = { allow_above = 0.95, deny_below = 0.05 } }

            [[permissions.decider]]
            kind = "rules"

            [[permissions.decider]]
            kind = "hook"
            command = ["my-judge", "--strict"]
            timeout = "5s"

            [[permissions.decider]]
            kind = "agent"
            agent = "judge"
        "#;
        let config = MachineConfig::parse(text).ok().unwrap().permissions;
        assert_eq!(config.guidance.as_deref(), Some("no network"));
        let names: Vec<String> = config
            .deciders
            .iter()
            .map(|decider| decider.decider().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "model typesafe/jev-1.13",
                "rules",
                "hook my-judge",
                "agent judge"
            ]
        );
        assert!(matches!(
            config.deciders[2],
            DeciderConfig::Hook { timeout, .. } if timeout == Duration::from_secs(5)
        ));
    }

    #[test]
    fn bad_deciders_are_refused() {
        for text in [
            "[[permissions.decider]]\nkind = \"hook\"\ncommand = []",
            "[[permissions.decider]]\nkind = \"shell\"",
            "[[permissions.decider]]\nkind = \"rules\"\nextra = 1",
            "[[permissions.decider]]\nkind = \"model\"\nurl = \"x\"\nmodel = \"m\"\napi_key_env = \"K\"\nquestion = { choice = { min_confidence = 0.5 } }",
            "[[permissions.decider]]\nkind = \"model\"\nurl = \"https://x\"\nmodel = \"m\"\napi_key_env = \"K\"\nquestion = { noul = { allow_above = 0.2, deny_below = 0.8 } }",
            "[[permissions.decider]]\nkind = \"model\"\nurl = \"https://x\"\nmodel = \"m\"\napi_key_env = \"K\"\nquestion = { choice = { min_confidence = 2 } }",
        ] {
            assert!(MachineConfig::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_values_agents_get_are_secret_unless_marked() {
        let text = "\
[environment]
inherit = ['API_KEY', 'UNSET']
set = { TARGET = '/cache', SHARED = 'every' }
not_secret = ['TARGET']

[agent.coder.environment]
set = { SHARED = 'own', LEVEL = 'debug' }
not_secret = ['LEVEL']
";
        let daemon = |name: &str| (name == "API_KEY").then(|| "k-1".to_string());
        let config = MachineConfig::parse_in(text, &daemon).ok().unwrap();
        let secrets: Vec<(String, String)> = config
            .secrets(&daemon)
            .into_iter()
            .map(|secret| (secret.kind, secret.value))
            .collect();
        assert_eq!(
            secrets,
            [("API_KEY", "k-1"), ("SHARED", "every"), ("SHARED", "own"),]
                .map(|(kind, value)| (kind.to_string(), value.to_string()))
        );
    }

    #[test]
    fn a_pattern_to_scrub_needs_a_kind_and_a_regex_that_compiles() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let problem = |text: &str| {
            std::fs::write(&path, text).unwrap();
            MachineConfig::load(&path).unwrap_err().to_string()
        };
        let broken = problem("[[scrub.pattern]]\nkind = 'customer'\nregex = 'CUST-('\n");
        assert!(broken.contains("config.toml:3: "), "{broken}");
        assert!(broken.contains("unclosed group"), "{broken}");
        for kind in [" ", "-"] {
            let unnamed = problem(&format!(
                "[[scrub.pattern]]\nkind = '{kind}'\nregex = 'CUST'\n"
            ));
            assert!(unnamed.contains("[[scrub.pattern]]"), "{unnamed}");
        }
    }
}
