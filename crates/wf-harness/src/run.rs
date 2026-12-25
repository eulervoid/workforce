use std::collections::HashSet;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    BooleanConfigOptionCapabilities, CancelNotification, ClientCapabilities,
    ClientSessionCapabilities, ContentBlock, Implementation, InitializeRequest, InitializeResponse,
    LoadSessionRequest, NewSessionRequest, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest, SessionConfigKind,
    SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionsCapabilities,
    SessionConfigSelectOptions, SessionId, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, TextContent,
};
use agent_client_protocol::v2::schema as v2;
use agent_client_protocol::{
    AcpAgent, AcpAgentConfig, Agent, Client, ConnectTo, LineDirection, v1 as acp_v1, v2 as acp_v2,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use wf_scrub::Scrubber;

pub use agent_client_protocol::v1::schema::StopReason;

use crate::background::{Background, BackgroundWork, Cancellable, Tracked};
use crate::permission::{PermissionRequest, Permissions};
use crate::transcript::{Direction, TranscriptEntry, TranscriptWriter};
use crate::turn_end::{Answer, TurnEnd};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("agent connection failed")]
    Protocol(#[from] agent_client_protocol::Error),
    #[error("writing the transcript failed")]
    Transcript(#[from] io::Error),
    #[error("the task that runs the agent panicked")]
    Panicked,
    #[error("the agent exited before it opened a session")]
    ExitedBeforeOpen,
    #[error(
        "the agent did not stop within {}; it was killed",
        humantime::format_duration(CLOSE_GRACE)
    )]
    Killed,
    #[error("the conversation is over")]
    Ended,
    #[error("the agent said nothing for {}", humantime::format_duration(*.0))]
    Silent(Duration),
    #[error("the agent can neither resume nor load a session it opened before")]
    CannotResume,
    #[error("the agent does not offer the model {model:?}; it offers: {}", .available.join(", "))]
    UnknownModel {
        model: String,
        available: Vec<String>,
    },
}

impl Error {
    /// Whether the agent says that it needs a login first, as one whose login lapsed does.
    pub fn needs_login(&self) -> bool {
        match self {
            Error::Protocol(error) => error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED,
            Error::Transcript(_)
            | Error::Panicked
            | Error::ExitedBeforeOpen
            | Error::Killed
            | Error::Ended
            | Error::Silent(_)
            | Error::CannotResume
            | Error::UnknownModel { .. } => false,
        }
    }
}

impl Error {
    /// Whether wf and the agent did not understand each other: one could not parse what the
    /// other sent, or does not know the request or its parameters, as when the two speak
    /// different drafts of ACP v2.
    pub fn misunderstood(&self) -> bool {
        match self {
            Error::Protocol(error) => [
                agent_client_protocol::ErrorCode::PARSE_ERROR,
                agent_client_protocol::ErrorCode::INVALID_REQUEST,
                agent_client_protocol::ErrorCode::METHOD_NOT_FOUND,
                agent_client_protocol::ErrorCode::INVALID_PARAMS,
            ]
            .contains(&error.code),
            Error::Transcript(_)
            | Error::Panicked
            | Error::ExitedBeforeOpen
            | Error::Killed
            | Error::Ended
            | Error::Silent(_)
            | Error::CannotResume
            | Error::UnknownModel { .. } => false,
        }
    }
}

/// The agent says its usage limit is reached, as its harness reports `errorKind: "rate_limit"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsageLimit {
    /// When the limit resets, if the agent said.
    pub resets_at: Option<Timestamp>,
}

impl Error {
    /// Whether the agent says its usage limit is reached; `now` places a reset time of day, such
    /// as `resets 7:50pm (Europe/Berlin)`, on the next time it comes.
    pub fn usage_limit(&self, now: Timestamp) -> Option<UsageLimit> {
        let Error::Protocol(error) = self else {
            return None;
        };
        let kind = error.data.as_ref()?.get("errorKind")?.as_str()?;
        (kind == "rate_limit").then(|| UsageLimit {
            resets_at: parse_reset(&error.message, now),
        })
    }
}

/// The time `message` says a limit resets, as `resets 7:50pm (Europe/Berlin)` or `resets 7pm`:
/// the next time of day after `now`, in the time zone named or else the machine's.
fn parse_reset(message: &str, now: Timestamp) -> Option<Timestamp> {
    let (_, after) = message.split_once("resets ")?;
    let (clock, rest) = after.split_once(char::is_whitespace).unwrap_or((after, ""));
    let (digits, is_pm) = match clock.to_ascii_lowercase().as_str() {
        text if text.ends_with("pm") => (text.trim_end_matches("pm").to_string(), true),
        text if text.ends_with("am") => (text.trim_end_matches("am").to_string(), false),
        _ => return None,
    };
    let (hour, minute) = digits.split_once(':').unwrap_or((&digits, "0"));
    let hour: i8 = hour.parse().ok().filter(|hour| (1..=12).contains(hour))?;
    let minute: i8 = minute
        .parse()
        .ok()
        .filter(|minute| (0..60).contains(minute))?;
    let hour = hour % 12 + if is_pm { 12 } else { 0 };
    let zone = rest
        .trim()
        .strip_prefix('(')
        .and_then(|zone| zone.split_once(')'))
        .and_then(|(name, _)| jiff::tz::TimeZone::get(name).ok())
        .unwrap_or_else(jiff::tz::TimeZone::system);
    let now = now.to_zoned_datetime(zone);
    let today = now
        .date()
        .at(hour, minute, 0, 0)
        .to_zoned_datetime(now.time_zone().clone())
        .ok()?;
    let reset = if today > now {
        today
    } else {
        today.checked_add(jiff::Span::new().days(1)).ok()?
    };
    Some(reset.timestamp())
}

/// A model an agent offers, as its model option lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// What `--model` takes.
    pub value: String,
    pub name: String,
    /// The agent uses it when no model is chosen.
    pub is_default: bool,
}

/// A select option of the agent in the model category, in either protocol.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelOption {
    id: String,
    current: String,
    /// The value and the name of each choice.
    choices: Vec<(String, String)>,
}

/// The model options among the options of a v1 session.
fn model_options(options: &[SessionConfigOption]) -> Vec<ModelOption> {
    options
        .iter()
        .filter(|option| option.category == Some(SessionConfigOptionCategory::Model))
        .filter_map(|option| {
            let SessionConfigKind::Select(select) = &option.kind else {
                return None;
            };
            let choices = match &select.options {
                SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
                SessionConfigSelectOptions::Grouped(groups) => {
                    groups.iter().flat_map(|group| &group.options).collect()
                }
                _ => Vec::new(),
            };
            Some(ModelOption {
                id: option.id.0.to_string(),
                current: select.current_value.0.to_string(),
                choices: choices
                    .into_iter()
                    .map(|choice| (choice.value.0.to_string(), choice.name.clone()))
                    .collect(),
            })
        })
        .collect()
}

/// The model options among the options of a v2 session.
fn model_options_v2(options: &[v2::SessionConfigOption]) -> Vec<ModelOption> {
    options
        .iter()
        .filter(|option| option.category == Some(v2::SessionConfigOptionCategory::Model))
        .filter_map(|option| {
            let v2::SessionConfigKind::Select(select) = &option.kind else {
                return None;
            };
            let choices = match &select.options {
                v2::SessionConfigSelectOptions::Ungrouped(choices) => choices.iter().collect(),
                v2::SessionConfigSelectOptions::Grouped(groups) => {
                    groups.iter().flat_map(|group| &group.options).collect()
                }
                _ => Vec::new(),
            };
            Some(ModelOption {
                id: option.config_id.0.to_string(),
                current: select.current_value.0.to_string(),
                choices: choices
                    .into_iter()
                    .map(|choice| (choice.value.0.to_string(), choice.name.clone()))
                    .collect(),
            })
        })
        .collect()
}

/// The current value of the agent's model option; `None` when it has none.
fn current_model(options: &[ModelOption]) -> Option<String> {
    options.first().map(|option| option.current.clone())
}

/// The id of the model option of the agent and the value of it that `wanted` names, by value or
/// by name.
fn choose_model(options: &[ModelOption], wanted: &str) -> Result<(String, String), Error> {
    for option in options {
        if let Some((value, _)) = option
            .choices
            .iter()
            .find(|(value, name)| value == wanted || name.eq_ignore_ascii_case(wanted))
        {
            return Ok((option.id.clone(), value.clone()));
        }
    }
    Err(Error::UnknownModel {
        model: wanted.to_string(),
        available: options
            .iter()
            .flat_map(|option| &option.choices)
            .map(|(value, name)| format!("{value} ({name})"))
            .collect(),
    })
}

/// Starts the agent, opens a session in `directory` to read the models it offers, and stops it
/// again without prompting it. Once the models are read, how the agent exits does not matter: one
/// that is still sending an update when its connection closes may exit with an error.
pub async fn models(agent: AcpAgentConfig, directory: PathBuf) -> Result<Vec<Model>, Error> {
    let (offer, mut offered) = oneshot::channel();
    let stopped = Client
        .v1()
        .connect_with(
            spawned(agent),
            async move |connection: acp_v1::ConnectionTo<Agent>| {
                connection
                    .send_request(initialize_v1())
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(directory))
                    .block_task()
                    .await?;
                let options = session.config_options.as_deref().unwrap_or_default();
                let models = model_options(options)
                    .into_iter()
                    .flat_map(|option| {
                        option.choices.into_iter().map(move |(value, name)| Model {
                            is_default: value == option.current,
                            value,
                            name,
                        })
                    })
                    .collect();
                // The receiver outlives the connection.
                let _ = offer.send(models);
                Ok(())
            },
        )
        .await;
    match offered.try_recv() {
        Ok(models) => Ok(models),
        Err(_) => {
            stopped?;
            Err(Error::ExitedBeforeOpen)
        }
    }
}

/// How wf introduces itself to an agent.
fn client_info() -> (String, String) {
    ("wf".to_string(), env!("CARGO_PKG_VERSION").to_string())
}

/// The v1 `initialize`. It says what the v2 one says, as the SDK carries it over to v1, so that an
/// agent that answers the v2 one with v1 goes on in v1 on the same connection instead of being
/// started again. Boolean options, which v2 has, are announced for that alone: wf reads only the
/// model option, a select.
fn initialize_v1() -> InitializeRequest {
    let (name, version) = client_info();
    let capabilities =
        ClientCapabilities::new().session(ClientSessionCapabilities::new().config_options(
            SessionConfigOptionsCapabilities::new().boolean(BooleanConfigOptionCapabilities::new()),
        ));
    InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(capabilities)
        .client_info(Implementation::new(name, version))
}

fn initialize_v2() -> v2::InitializeRequest {
    let (name, version) = client_info();
    v2::InitializeRequest::new(ProtocolVersion::V2, v2::Implementation::new(name, version))
}

/// `agent`, started so that it inherits no descriptor of wf beyond stdin, stdout and stderr.
///
/// On macOS std creates a pipe and sets close-on-exec on it in two steps, as there is no
/// `pipe2`, and sockets the same way. A process spawned on another thread in between inherits
/// that end: an agent that holds the write end of the pipe a `git` call reads keeps the call
/// waiting until the agent exits. `AcpAgent` builds its `Command` itself, so neither a `pre_exec`
/// nor `POSIX_SPAWN_CLOEXEC_DEFAULT` can be set on it, and a lock around spawns would not cover
/// pipes and sockets opened by other code. So the agent starts through `sh`, which closes every
/// descriptor above stderr and then becomes the agent. Elsewhere std creates them close-on-exec
/// at once and the agent starts as it is.
fn spawned(agent: AcpAgentConfig) -> AcpAgent {
    if cfg!(target_os = "macos") {
        AcpAgent::new(
            AcpAgentConfig::new("/bin/sh")
                .arg("-c")
                .arg(CLOSE_INHERITED)
                .arg("sh")
                .arg(agent.command().to_string_lossy())
                .args(agent.arguments())
                .envs(agent.environment()),
        )
    } else {
        AcpAgent::new(agent)
    }
}

/// Whether `update` is the agent working on the prompt, so that it read it. Updates about the
/// session (its commands, mode, options, title, usage) come when the agent likes, also before it
/// read a prompt that was sent; so does a notice or a compaction. Only v1 needs to guess: a v2
/// agent answers the prompt once it took it.
fn works_on_the_turn(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::UserMessageChunk(_)
            | SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::AgentThoughtChunk(_)
            | SessionUpdate::ToolCall(_)
            | SessionUpdate::ToolCallUpdate(_)
            | SessionUpdate::Plan(_)
    )
}

/// [`works_on_the_turn`] in v2.
fn works_on_the_turn_v2(update: &v2::SessionUpdate) -> bool {
    matches!(
        update,
        v2::SessionUpdate::AgentMessageChunk(_)
            | v2::SessionUpdate::AgentMessage(_)
            | v2::SessionUpdate::AgentThoughtChunk(_)
            | v2::SessionUpdate::AgentThought(_)
            | v2::SessionUpdate::ToolCallUpdate(_)
            | v2::SessionUpdate::PlanUpdate(_)
    )
}

/// The user message `update` says the agent inserted (v2).
fn inserted_message(update: &v2::SessionUpdate) -> Option<&v2::MessageId> {
    if let v2::SessionUpdate::UserMessage(message) = update {
        Some(&message.message_id)
    } else if let v2::SessionUpdate::UserMessageChunk(chunk) = update {
        Some(&chunk.message_id)
    } else {
        None
    }
}

/// Whether `update` ends a block of tool calls: the first message chunk after one or more of
/// them, or the [`BLOCK_CALLS`]th of them without text between.
fn ends_a_block(update: &SessionUpdate, shared: &Shared) -> bool {
    match update {
        SessionUpdate::ToolCall(_) => shared.called(),
        SessionUpdate::AgentMessageChunk(_) => shared.wrote(),
        SessionUpdate::UserMessageChunk(_)
        | SessionUpdate::AgentThoughtChunk(_)
        | SessionUpdate::ToolCallUpdate(_)
        | SessionUpdate::Plan(_)
        | SessionUpdate::AvailableCommandsUpdate(_)
        | SessionUpdate::CurrentModeUpdate(_)
        | SessionUpdate::ConfigOptionUpdate(_)
        | SessionUpdate::SessionInfoUpdate(_)
        | SessionUpdate::UsageUpdate(_)
        | SessionUpdate::Notice(_)
        | SessionUpdate::CompactionUpdate(_)
        | SessionUpdate::CompactionSummaryChunk(_)
        | _ => false,
    }
}

/// [`ends_a_block`] in v2, where a tool call is an upsert: an id seen for the first time is a
/// new call.
fn ends_a_block_v2(update: &v2::SessionUpdate, shared: &Shared) -> bool {
    match update {
        v2::SessionUpdate::ToolCallUpdate(call) => {
            let new = shared
                .tool_calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(call.tool_call_id.0.to_string());
            new && shared.called()
        }
        v2::SessionUpdate::AgentMessageChunk(_) => shared.wrote(),
        v2::SessionUpdate::UserMessageChunk(_)
        | v2::SessionUpdate::UserMessage(_)
        | v2::SessionUpdate::AgentMessage(_)
        | v2::SessionUpdate::AgentThoughtChunk(_)
        | v2::SessionUpdate::AgentThought(_)
        | v2::SessionUpdate::StateUpdate(_)
        | v2::SessionUpdate::ToolCallContentChunk(_)
        | v2::SessionUpdate::TerminalUpdate(_)
        | v2::SessionUpdate::TerminalOutputChunk(_)
        | v2::SessionUpdate::PlanUpdate(_)
        | v2::SessionUpdate::PlanRemoved(_)
        | v2::SessionUpdate::AvailableCommandsUpdate(_)
        | v2::SessionUpdate::ConfigOptionUpdate(_)
        | _ => false,
    }
}

/// How a v2 turn ended, from its `idle` state. An `error` stop fails the turn with its JSON-RPC
/// error; a turn that ends without a stop reason, or with one wf does not know, ended as the agent
/// meant it to, as ACP asks a client to take it.
fn stop_of(idle: v2::IdleStateUpdate) -> Result<StopReason, Error> {
    match idle.stop_reason {
        None | Some(v2::StopReason::EndTurn) => Ok(StopReason::EndTurn),
        Some(v2::StopReason::MaxTokens) => Ok(StopReason::MaxTokens),
        Some(v2::StopReason::MaxTurnRequests) => Ok(StopReason::MaxTurnRequests),
        Some(v2::StopReason::Refusal) => Ok(StopReason::Refusal),
        Some(v2::StopReason::Cancelled) => Ok(StopReason::Cancelled),
        Some(v2::StopReason::Error(stop)) => {
            Err(Error::Protocol(stop.error.map_or_else(
                agent_client_protocol::Error::internal_error,
                |error| (*error).into(),
            )))
        }
        Some(v2::StopReason::Other(_) | _) => Ok(StopReason::EndTurn),
    }
}

/// Closes every descriptor above stderr, then runs its arguments in its place.
const CLOSE_INHERITED: &str = r#"for path in /dev/fd/*; do
    descriptor=${path##*/}
    [ "$descriptor" -gt 2 ] && eval "exec $descriptor>&-"
done
exec "$@""#;

/// A harness wf knows how to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnownHarness {
    ClaudeCode,
    Opencode,
    Codex,
    GeminiCli,
}

impl KnownHarness {
    /// Every known harness, in the order they are offered.
    pub const ALL: [KnownHarness; 4] = [
        KnownHarness::ClaudeCode,
        KnownHarness::Opencode,
        KnownHarness::Codex,
        KnownHarness::GeminiCli,
    ];

    /// The harness called `name`, if wf knows it.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|harness| harness.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            KnownHarness::ClaudeCode => "claude-code",
            KnownHarness::Opencode => "opencode",
            KnownHarness::Codex => "codex",
            KnownHarness::GeminiCli => "gemini-cli",
        }
    }

    /// The command that starts it in ACP mode.
    pub fn command(self) -> AcpAgentConfig {
        match self {
            KnownHarness::ClaudeCode => AcpAgentConfig::new("claude-agent-acp"),
            KnownHarness::Opencode => AcpAgentConfig::new("opencode").arg("acp"),
            KnownHarness::Codex => AcpAgentConfig::new("codex-acp"),
            KnownHarness::GeminiCli => AcpAgentConfig::new("gemini").arg("--experimental-acp"),
        }
    }
}

/// The id an agent gives a session it opens, which it can resume or load later by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSessionId(pub String);

/// Which session of the agent a conversation opens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opening {
    New,
    /// A session an earlier conversation opened. In v1 the agent resumes it if it can, or else
    /// loads it, and the history a load replays is not recorded again; in v2 it resumes it
    /// without replaying anything.
    Resume(AgentSessionId),
}

/// A version of ACP, ordered from the oldest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// What is spoken to an agent that offers only v1, or to a harness the machine config sends
    /// back to it.
    V1,
    /// The default. It is unstable upstream, behind the SDK's `unstable_protocol_v2`, and may
    /// change in a minor release of the SDK; `agent-client-protocol` is pinned to its minor
    /// version so that wf's side changes only when the SDK is updated on purpose.
    #[default]
    V2,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Protocol::V1 => "v1",
            Protocol::V2 => "v2",
        })
    }
}

/// What it takes to start an agent: the command, where it works and how it is answered. Every
/// line that crosses the connection is appended to `transcript`.
pub struct Launch<W> {
    pub agent: AcpAgentConfig,
    /// The highest version of ACP to speak: with `V2` an agent that offers only v1 is spoken to
    /// in v1.
    pub protocol: Protocol,
    pub opening: Opening,
    /// The model to prompt, as the agent names it: the value or the name of an option it offers.
    /// Without one the agent keeps its own default.
    pub model: Option<String>,
    pub directory: PathBuf,
    pub permissions: Arc<dyn Permissions>,
    pub transcript: W,
    /// Scrubs each line of the transcript before it is written; what the agent is sent and says is
    /// not changed.
    pub scrubber: Arc<Scrubber>,
    /// How long a turn may go without a line from the agent while it does not wait on the
    /// principal, by a permission request or, in v2, by saying `requires_action`; the turn then
    /// fails with [`Error::Silent`].
    pub silence_limit: Duration,
}

/// Writes into the transcript of a [`Conversation`].
#[derive(Clone)]
pub struct Recorder(Arc<Shared>);

impl Recorder {
    pub fn record(&self, entry: TranscriptEntry) {
        self.0.transcript.record(entry);
    }
}

struct Turn {
    prompt: String,
    reply: oneshot::Sender<Result<(StopReason, String), Error>>,
    /// How many cancels were asked for when the turn was: a later one cancels it, also one that
    /// came before the task picked the turn up.
    cancels_before: u64,
}

/// A prompt for the turn that runs (v2).
struct FurtherPrompt {
    prompt: String,
    reply: oneshot::Sender<Result<(), NotInserted>>,
}

/// Why the agent did not take in a further prompt.
#[derive(Debug, thiserror::Error)]
pub enum NotInserted {
    /// It was not sent: no turn runs, or the one that does was cancelled.
    #[error("no turn runs that could take the prompt in")]
    NoTurn,
    /// The agent answered it with an error, as it does when the turn is cancelled first.
    #[error("the agent did not take the prompt in")]
    Refused(#[source] agent_client_protocol::Error),
    #[error("the conversation is over")]
    Ended,
}

/// How long [`Conversation::close`] waits for the agent to exit before it kills it.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// How often a turn checks how long the agent has been silent, at most: a tenth of the limit,
/// so that a short limit is not overrun by a whole check.
const SILENCE_CHECK: Duration = Duration::from_secs(1);

/// How many tool calls without text between them end a block, as text after them does.
pub const BLOCK_CALLS: u64 = 50;

/// The task that talks to the agent. Aborting it drops the agent's process, which kills its
/// process group, so a conversation that is dropped, or a start that is given up, leaves nothing
/// running.
struct AgentTask(Option<JoinHandle<Result<(), Error>>>);

impl Drop for AgentTask {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.abort();
        }
    }
}

/// What the handlers of the connection, the turns and the [`Conversation`] share.
struct Shared {
    transcript: TranscriptWriter<Box<dyn Write + Send>>,
    /// When the agent was last heard from.
    heard_at: Mutex<tokio::time::Instant>,
    /// When the agent last sent something of its work in the session, as
    /// [`Conversation::last_sent`] tells it.
    last_sent: Mutex<Option<Timestamp>>,
    /// How many permission requests of the agent wait on an answer: a turn that waits on the
    /// principal is not silent.
    asking: AtomicUsize,
    /// The agent said its work waits on the principal (v2 `requires_action`).
    requires_action: AtomicBool,
    /// The session the conversation opened, once it is known (v2): only its own state ends a
    /// turn, not that of a subagent's session.
    session: Mutex<Option<String>>,
    /// What the agent says in the turn that runs, as `reply` returns it.
    said: Mutex<String>,
    /// The tool calls of the turn that runs since the agent last wrote text.
    calls: AtomicU64,
    /// The ids of the tool calls the agent announced (v2).
    tool_calls: Mutex<HashSet<String>>,
    /// The terminals, tool calls and subagents of the session, and what its latest state listed
    /// as running in the background (v2).
    tracked: Mutex<Tracked>,
    /// What the session runs in the background, as [`Conversation::background`] tells it. Only
    /// the task that runs the turns sets it, as it takes in each state: a turn the agent takes up
    /// by itself is told before the list it comes with, so [`Conversation::settle`] never sees
    /// an empty list without the turn that started with it.
    background: watch::Sender<Background>,
    /// Whether the prompt of the turn that runs was sent and not accepted yet (v1): the agent
    /// accepts it with its first update that works on the turn, or with its answer.
    unaccepted: AtomicBool,
    /// While a loaded session replays its history, the updates are neither recorded nor heard
    /// (v1).
    replaying: AtomicBool,
    /// Counts the cancels asked for. A watch keeps the latest value, so no cancel is lost, and
    /// both the turn and a permission request it waits on see it.
    cancel: watch::Sender<u64>,
    /// Counts the turns the agent accepted, as [`Conversation::accepted`] tells them.
    accepted: watch::Sender<u64>,
    /// Counts the blocks of tool calls that ended, as [`Conversation::blocks`] tells them.
    blocks: watch::Sender<u64>,
}

impl Shared {
    fn hear(&self) {
        *self
            .heard_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = tokio::time::Instant::now();
    }

    /// Notes that the agent sent something of its work in the session.
    fn sent(&self) {
        *self
            .last_sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Timestamp::now());
    }

    fn is_session(&self, id: &str) -> bool {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_deref()
            == Some(id)
    }

    fn opened(&self, id: &str) {
        *self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(id.to_string());
    }

    fn say(&self, text: &str) {
        self.said
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_str(text);
    }

    fn accept(&self) {
        self.accepted.send_modify(|turns| *turns += 1);
    }

    /// Counts a new tool call; whether it ends a block.
    fn called(&self) -> bool {
        let made = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if made < BLOCK_CALLS {
            return false;
        }
        self.calls.store(0, Ordering::SeqCst);
        true
    }

    /// Notes that the agent wrote text; whether it ends a block.
    fn wrote(&self) -> bool {
        self.calls.swap(0, Ordering::SeqCst) > 0
    }

    fn end_block(&self) {
        self.blocks.send_modify(|blocks| *blocks += 1);
    }

    /// Sets up for `turn`; whether a cancel came for it before it started.
    fn begin(&self, turn: &Turn, cancelled_turn: &mut watch::Receiver<u64>) -> bool {
        // A cancel asked for while no turn ran, or too late for the last one, is not meant for
        // this turn; one since it was asked for is.
        let cancelled_early = *cancelled_turn.borrow_and_update() != turn.cancels_before;
        self.said
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.calls.store(0, Ordering::SeqCst);
        self.hear();
        cancelled_early
    }

    /// Sets up for a turn the agent took up by itself: only a cancel from now on is meant for it.
    /// What the agent said since the last turn is kept: the updates of this one are taken in as
    /// they come, also before the turn is seen to start.
    fn begin_unprompted(&self, cancelled_turn: &mut watch::Receiver<u64>) {
        cancelled_turn.borrow_and_update();
        self.hear();
    }

    /// Takes in an update of the session itself (v2).
    fn track(&self, update: &v2::SessionUpdate) {
        self.tracked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .note(update);
    }

    /// What runs in the background, as the latest state said (v2).
    fn tracked_background(&self) -> Background {
        self.tracked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .background()
    }

    /// Tells what runs in the background as of `state`, and gives its update (v2).
    fn take_in(&self, state: State) -> v2::StateUpdate {
        self.background.send_replace(state.background);
        state.update
    }

    /// The background work of the session that wf may cancel (v2).
    fn cancellable(&self) -> Vec<Cancellable> {
        self.tracked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancellable()
    }

    fn take_said(&self) -> String {
        std::mem::take(
            &mut *self
                .said
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    /// Waits for `end`, the end of the turn, and sends `cancel` for every cancel asked for
    /// meanwhile. A turn whose transcript cannot be written, or whose agent went silent, fails:
    /// nobody could follow it, or it hangs.
    async fn wait(
        &self,
        end: impl Future<Output = Result<StopReason, Error>>,
        cancelled_turn: &mut watch::Receiver<u64>,
        cancel: impl Fn() -> Result<(), agent_client_protocol::Error>,
        silence_limit: Duration,
    ) -> Result<StopReason, Error> {
        let silence_check = SILENCE_CHECK.min(silence_limit / 10);
        let mut transcript_failed = self.transcript.failed();
        tokio::pin!(end);
        loop {
            tokio::select! {
                stop = &mut end => return stop,
                Ok(()) = cancelled_turn.changed() => cancel()?,
                Ok(_) = transcript_failed.wait_for(|failed| *failed) => {
                    return Err(match self.transcript.finish() {
                        Err(error) => Error::Transcript(error),
                        Ok(()) => Error::Ended,
                    });
                }
                () = tokio::time::sleep(silence_check) => {
                    let heard = *self
                        .heard_at
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if self.asking.load(Ordering::SeqCst) == 0
                        && !self.requires_action.load(Ordering::SeqCst)
                        && heard.elapsed() >= silence_limit
                    {
                        return Err(Error::Silent(silence_limit));
                    }
                }
            }
        }
    }
}

/// The session a conversation opened.
struct Opened {
    session: AgentSessionId,
    model: Option<String>,
    protocol: Protocol,
}

/// What the client implementation that runs takes over: the session to open and the turns to
/// run in it. It is behind a lock, which an implementation takes once the agent answered its
/// `initialize`: a v2 one that is given up for v1 never gets that answer, and leaves it to the
/// v1 one.
struct Driver {
    opening: Opening,
    model: Option<String>,
    directory: PathBuf,
    silence_limit: Duration,
    turns: mpsc::Receiver<Turn>,
    /// Prompts for the turn that runs (v2).
    further: mpsc::Receiver<FurtherPrompt>,
    /// Told once the session is open, or why it could not be.
    opened: Option<oneshot::Sender<Result<Opened, Error>>>,
    /// Told when the turns are over, so the connection can end.
    done: Option<oneshot::Sender<Result<(), Error>>>,
    /// Told of the turns the agent takes up by itself (v2).
    unprompted: mpsc::UnboundedSender<Unprompted>,
}

/// What the agent says that decides whether a turn is over (v2), in the order it says it.
enum TurnEvent {
    State(State),
    /// It inserted the user message with this id.
    Inserted(v2::MessageId),
    Answered(AnsweredPrompt),
}

/// The agent's answer to a further prompt of a turn (v2).
struct AnsweredPrompt {
    /// Which of the further prompts of the turn, counted from the first.
    number: usize,
    result: Result<v2::MessageId, agent_client_protocol::Error>,
    reply: oneshot::Sender<Result<(), NotInserted>>,
}

/// A state of the session (v2), with what its list said runs in the background.
struct State {
    update: v2::StateUpdate,
    background: Background,
}

/// A turn that did not begin with [`Conversation::reply`] (v2).
enum Unprompted {
    Started,
    Ended(Result<(StopReason, String), Error>),
}

impl Driver {
    /// Tells how the conversation went, once it is over.
    fn finish(&mut self, result: Result<(), Error>) {
        if let Some(done) = self.done.take() {
            let _ = done.send(result);
        }
    }

    /// Tells that the session is open, or why it is not; whether it is.
    fn open(&mut self, opened: Result<Opened, Error>) -> bool {
        let is_open = opened.is_ok();
        if let Some(sender) = self.opened.take() {
            let _ = sender.send(opened);
        }
        is_open
    }
}

/// The v1 client: it records the turns' text and answers permission requests itself.
fn client_v1(
    shared: Arc<Shared>,
    driver: Arc<tokio::sync::Mutex<Driver>>,
    permissions: Arc<dyn Permissions>,
) -> impl ConnectTo<Agent> {
    let notified = Arc::clone(&shared);
    let asked = Arc::clone(&shared);
    Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _connection| {
                let shared = &notified;
                if shared.replaying.load(Ordering::SeqCst) {
                    return Ok(());
                }
                if works_on_the_turn(&notification.update) {
                    shared.sent();
                    if shared.unaccepted.swap(false, Ordering::SeqCst) {
                        shared.accept();
                    }
                }
                if ends_a_block(&notification.update, shared) {
                    shared.end_block();
                }
                if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    && let ContentBlock::Text(text) = chunk.content
                {
                    shared.say(&text.text);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _connection| {
                let shared = &asked;
                // A request that is still undecided when its turn is cancelled is answered
                // `cancelled`, as ACP v1 asks of a client.
                let mut cancelled = shared.cancel.subscribe();
                shared.asking.fetch_add(1, Ordering::SeqCst);
                let outcome = tokio::select! {
                    decision = permissions.decide(PermissionRequest::of(&request.tool_call.fields)) => {
                        shared.transcript.record(TranscriptEntry::decision(
                            Timestamp::now(),
                            Some(&request.tool_call.tool_call_id.0),
                            &decision,
                        ));
                        decision.permission.answer(&request.options)
                    }
                    _ = cancelled.changed() => Ok(RequestPermissionOutcome::Cancelled),
                };
                shared.asking.fetch_sub(1, Ordering::SeqCst);
                shared.hear();
                match outcome {
                    Ok(outcome) => responder.respond(RequestPermissionResponse::new(outcome)),
                    Err(missing) => responder.respond_with_error(
                        agent_client_protocol::Error::invalid_params().data(missing.to_string()),
                    ),
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .with_spawned(async move |connection: acp_v1::ConnectionTo<Agent>| {
            let initialized = connection.send_request(initialize_v1()).block_task().await;
            let mut driver = driver.lock().await;
            let result = run_v1(&connection, initialized, &mut driver, &shared).await;
            driver.finish(result);
            Ok(())
        })
}

/// Opens the session in v1 and runs its turns.
async fn run_v1(
    connection: &acp_v1::ConnectionTo<Agent>,
    initialized: Result<InitializeResponse, agent_client_protocol::Error>,
    driver: &mut Driver,
    shared: &Shared,
) -> Result<(), Error> {
    let opened = match initialized {
        Ok(initialized) => open_v1(connection, initialized, driver, shared).await,
        Err(error) => Err(error.into()),
    };
    let session_id = match &opened {
        Ok(opened) => SessionId::new(opened.session.0.clone()),
        Err(_) => SessionId::new(""),
    };
    if !driver.open(opened) {
        return Ok(());
    }
    let cancel = || connection.send_notification(CancelNotification::new(session_id.clone()));
    let mut cancelled_turn = shared.cancel.subscribe();
    while let Some(turn) = driver.turns.recv().await {
        let cancelled_early = shared.begin(&turn, &mut cancelled_turn);
        shared.unaccepted.store(true, Ordering::SeqCst);
        let request = connection
            .send_request(PromptRequest::new(
                session_id.clone(),
                vec![ContentBlock::Text(TextContent::new(turn.prompt))],
            ))
            .block_task();
        // Sent after the prompt, which `send_request` has sent already.
        if cancelled_early {
            cancel()?;
        }
        let end = async {
            let response = request.await?;
            Ok(response.stop_reason)
        };
        let stop = shared
            .wait(end, &mut cancelled_turn, cancel, driver.silence_limit)
            .await;
        let failed = stop.is_err();
        if shared.unaccepted.swap(false, Ordering::SeqCst) && !failed {
            shared.accept();
        }
        let _ = turn.reply.send(stop.map(|stop| (stop, shared.take_said())));
        // The agent is left mid-turn: it is not prompted again.
        if failed {
            break;
        }
    }
    Ok(())
}

async fn open_v1(
    connection: &acp_v1::ConnectionTo<Agent>,
    initialized: InitializeResponse,
    driver: &Driver,
    shared: &Shared,
) -> Result<Opened, Error> {
    let capabilities = initialized.agent_capabilities;
    let directory = driver.directory.clone();
    let (session_id, options) = match &driver.opening {
        Opening::New => {
            let session = connection
                .send_request(NewSessionRequest::new(directory))
                .block_task()
                .await?;
            (session.session_id, session.config_options)
        }
        Opening::Resume(AgentSessionId(id))
            if capabilities.session_capabilities.resume.is_some() =>
        {
            let session_id = SessionId::new(id.clone());
            let resumed = connection
                .send_request(ResumeSessionRequest::new(session_id.clone(), directory))
                .block_task()
                .await?;
            (session_id, resumed.config_options)
        }
        Opening::Resume(AgentSessionId(id)) if capabilities.load_session => {
            let session_id = SessionId::new(id.clone());
            shared.replaying.store(true, Ordering::SeqCst);
            let loaded = connection
                .send_request(LoadSessionRequest::new(session_id.clone(), directory))
                .block_task()
                .await;
            shared.replaying.store(false, Ordering::SeqCst);
            (session_id, loaded?.config_options)
        }
        Opening::Resume(_) => return Err(Error::CannotResume),
    };
    let options = model_options(options.as_deref().unwrap_or_default());
    let mut current = current_model(&options);
    if let Some(wanted) = &driver.model {
        let (option, value) = choose_model(&options, wanted)?;
        let set = connection
            .send_request(SetSessionConfigOptionRequest::new(
                session_id.clone(),
                option,
                value.as_str(),
            ))
            .block_task()
            .await?;
        // An agent that leaves its options out of the answer runs the model it was set to.
        current = current_model(&model_options(&set.config_options)).or(Some(value));
    }
    Ok(Opened {
        session: AgentSessionId(session_id.0.to_string()),
        model: current,
        protocol: Protocol::V1,
    })
}

/// The v2 client. Only the opened session's own state ends a turn; a subagent's session is
/// recorded and nothing more.
fn client_v2(
    shared: Arc<Shared>,
    driver: Arc<tokio::sync::Mutex<Driver>>,
    permissions: Arc<dyn Permissions>,
) -> impl ConnectTo<Agent> {
    let (events, mut incoming_events) = mpsc::unbounded_channel::<TurnEvent>();
    let answers = events.clone();
    let notified = Arc::clone(&shared);
    let asked = Arc::clone(&shared);
    Client
        .v2()
        .on_receive_notification(
            async move |notification: v2::UpdateSessionNotification, _connection| {
                let shared = &notified;
                if !shared.is_session(&notification.session_id.0) {
                    return Ok(());
                }
                if works_on_the_turn_v2(&notification.update) {
                    shared.sent();
                }
                if ends_a_block_v2(&notification.update, shared) {
                    shared.end_block();
                }
                shared.track(&notification.update);
                if let v2::SessionUpdate::AgentMessageChunk(chunk) = &notification.update
                    && let v2::ContentBlock::Text(text) = &chunk.content
                {
                    shared.say(&text.text);
                }
                if let Some(message) = inserted_message(&notification.update) {
                    let _ = events.send(TurnEvent::Inserted(message.clone()));
                }
                if let v2::SessionUpdate::StateUpdate(state) = notification.update {
                    shared.requires_action.store(
                        matches!(state, v2::StateUpdate::RequiresAction(_)),
                        Ordering::SeqCst,
                    );
                    let _ = events.send(TurnEvent::State(State {
                        update: state,
                        background: shared.tracked_background(),
                    }));
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: v2::RequestPermissionRequest,
                        responder: acp_v2::Responder<v2::RequestPermissionResponse>,
                        connection: acp_v2::ConnectionTo<Agent>| {
                let shared = Arc::clone(&asked);
                let permissions = Arc::clone(&permissions);
                // Decided in a task of its own, so that the agent's `$/cancel_request` for it
                // still comes through: in v2 the agent withdraws a request of a cancelled turn.
                connection.spawn(async move {
                    let withdrawn = responder.cancellation();
                    shared.asking.fetch_add(1, Ordering::SeqCst);
                    let outcome = tokio::select! {
                        decision = permissions.decide(PermissionRequest::of_v2(&request)) => {
                            shared.transcript.record(TranscriptEntry::decision(
                                Timestamp::now(),
                                PermissionRequest::tool_call_v2(&request),
                                &decision,
                            ));
                            decision.permission.answer_v2(&request.options)
                        }
                        () = withdrawn.cancelled() => Ok(v2::RequestPermissionOutcome::Cancelled(
                            v2::CancelledPermissionOutcome::new(),
                        )),
                    };
                    shared.asking.fetch_sub(1, Ordering::SeqCst);
                    shared.hear();
                    match outcome {
                        Ok(outcome) => {
                            responder.respond(v2::RequestPermissionResponse::new(outcome))
                        }
                        Err(missing) => responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params()
                                .data(missing.to_string()),
                        ),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .with_spawned(async move |connection: acp_v2::ConnectionTo<Agent>| {
            let initialized = connection.send_request(initialize_v2()).block_task().await;
            let mut driver = driver.lock().await;
            let result = run_v2(
                &connection,
                initialized,
                &mut driver,
                &shared,
                &answers,
                &mut incoming_events,
            )
            .await;
            driver.finish(result);
            Ok(())
        })
}

/// Opens the session in v2 and runs its turns.
async fn run_v2(
    connection: &acp_v2::ConnectionTo<Agent>,
    initialized: Result<v2::InitializeResponse, agent_client_protocol::Error>,
    driver: &mut Driver,
    shared: &Shared,
    answers: &mpsc::UnboundedSender<TurnEvent>,
    events: &mut mpsc::UnboundedReceiver<TurnEvent>,
) -> Result<(), Error> {
    let opened = match initialized {
        Ok(_) => open_v2(connection, driver, shared).await,
        Err(error) => Err(error.into()),
    };
    let session_id = match &opened {
        Ok(opened) => v2::SessionId::new(opened.session.0.clone()),
        Err(_) => v2::SessionId::new(""),
    };
    if !driver.open(opened) {
        return Ok(());
    }
    let cancel =
        || connection.send_notification(v2::CancelSessionNotification::new(session_id.clone()));
    // The callback runs before the SDK takes in the agent's next message, so an answer is told in
    // its place among the states and messages.
    let send_further = |number: usize, further: FurtherPrompt| {
        let answers = answers.clone();
        connection
            .prepare_request(prompt_v2(&session_id, further.prompt))
            .on_receiving_result(async move |result| {
                let _ = answers.send(TurnEvent::Answered(AnsweredPrompt {
                    number,
                    result: result.map(|response| response.message_id),
                    reply: further.reply,
                }));
                Ok(())
            })
    };
    let mut cancelled_turn = shared.cancel.subscribe();
    loop {
        // Between turns the agent may take one up by itself, or be told something while it waits
        // for its background work.
        let turn = tokio::select! {
            turn = driver.turns.recv() => match turn {
                Some(turn) => turn,
                None => break,
            },
            begins = unprompted_turn(&mut driver.further, events, shared) => {
                // Told before the list its state comes with, which may be empty.
                let _ = driver.unprompted.send(Unprompted::Started);
                let begins = match begins {
                    UnpromptedTurn::TakenUp(state) => {
                        shared.take_in(state);
                        TurnBegins::TakenUp
                    }
                    UnpromptedTurn::Told(further) => TurnBegins::Told(further),
                };
                shared.begin_unprompted(&mut cancelled_turn);
                let turn = RunningTurn {
                    events,
                    further: &mut driver.further,
                    cancels_before: *cancelled_turn.borrow(),
                    shared,
                };
                let stop = shared
                    .wait(
                        turn.end::<std::future::Pending<_>>(begins, send_further),
                        &mut cancelled_turn,
                        cancel,
                        driver.silence_limit,
                    )
                    .await;
                let failed = stop.is_err();
                let _ = driver
                    .unprompted
                    .send(Unprompted::Ended(stop.map(|stop| (stop, shared.take_said()))));
                if failed {
                    break;
                }
                continue;
            }
        };
        let cancelled_early = shared.begin(&turn, &mut cancelled_turn);
        // States from before the prompt are not about its turn.
        while let Ok(event) = events.try_recv() {
            if let TurnEvent::State(state) = event {
                shared.take_in(state);
            }
        }
        let request = connection
            .send_request(prompt_v2(&session_id, turn.prompt))
            .block_task();
        if cancelled_early {
            cancel()?;
        }
        let running = RunningTurn {
            events,
            further: &mut driver.further,
            cancels_before: turn.cancels_before,
            shared,
        };
        let stop = shared
            .wait(
                running.end(TurnBegins::Prompted(request), send_further),
                &mut cancelled_turn,
                cancel,
                driver.silence_limit,
            )
            .await;
        let failed = stop.is_err();
        let _ = turn.reply.send(stop.map(|stop| (stop, shared.take_said())));
        if failed {
            break;
        }
    }
    cancel_background(connection, &session_id, shared).await;
    Ok(())
}

/// Asks the agent to cancel each thing it runs in the background that it lets wf cancel, so that
/// nothing it started outlives the conversation. An agent that refuses, as one whose work ended
/// meanwhile does, is not asked again.
async fn cancel_background(
    connection: &acp_v2::ConnectionTo<Agent>,
    session_id: &v2::SessionId,
    shared: &Shared,
) {
    for cancellable in shared.cancellable() {
        let _ = match cancellable {
            Cancellable::Terminal(terminal) => connection
                .send_request(v2::CancelTerminalRequest::new(session_id.clone(), terminal))
                .block_task()
                .await
                .map(drop),
            Cancellable::ToolCall(call) => connection
                .send_request(v2::CancelToolCallRequest::new(session_id.clone(), call))
                .block_task()
                .await
                .map(drop),
        };
    }
}

fn prompt_v2(session_id: &v2::SessionId, prompt: String) -> v2::PromptRequest {
    v2::PromptRequest::new(
        session_id.clone(),
        vec![v2::ContentBlock::Text(v2::TextContent::new(prompt))],
    )
}

/// A turn that begins between two that wf prompts (v2).
enum UnpromptedTurn {
    /// The agent took it up by itself, with this state.
    TakenUp(State),
    /// The agent is told something while only its background work runs.
    Told(FurtherPrompt),
}

/// Waits for such a turn, taking in the `idle` states that come before it. A further prompt is
/// refused when nothing runs in the background, as nobody would wait for a turn it began.
async fn unprompted_turn(
    further: &mut mpsc::Receiver<FurtherPrompt>,
    events: &mut mpsc::UnboundedReceiver<TurnEvent>,
    shared: &Shared,
) -> UnpromptedTurn {
    loop {
        tokio::select! {
            Some(further) = further.recv() => {
                if shared.background.borrow().is_running() {
                    return UnpromptedTurn::Told(further);
                }
                let _ = further.reply.send(Err(NotInserted::NoTurn));
            }
            Some(event) = events.recv() => match event {
                TurnEvent::State(state) => match state.update {
                    v2::StateUpdate::Idle(_) => {
                        shared.take_in(state);
                    }
                    v2::StateUpdate::Running(_)
                    | v2::StateUpdate::RequiresAction(_)
                    | v2::StateUpdate::Unknown(_)
                    | v2::StateUpdate::Other(_)
                    | _ => return UnpromptedTurn::TakenUp(state),
                },
                // Only a state starts a turn, and a turn ends with its further prompts answered.
                TurnEvent::Inserted(_) | TurnEvent::Answered(_) => {}
            },
            else => std::future::pending().await,
        }
    }
}

/// How a v2 turn begins.
enum TurnBegins<Request> {
    /// With a prompt, answered by the request.
    Prompted(Request),
    /// The agent took it up by itself.
    TakenUp,
    /// With a further prompt, sent while the agent was idle.
    Told(FurtherPrompt),
}

/// A v2 turn that runs, and what it takes in until it is over.
struct RunningTurn<'a> {
    events: &'a mut mpsc::UnboundedReceiver<TurnEvent>,
    further: &'a mut mpsc::Receiver<FurtherPrompt>,
    /// How many cancels were asked for that are not meant for this turn: once there are more, it
    /// takes no further prompt, which would set the agent to work again.
    cancels_before: u64,
    shared: &'a Shared,
}

impl RunningTurn<'_> {
    /// The end of the turn that begins with `begins`: the agent accepted its prompt with its
    /// answer, went `idle` after it worked on it, and answered every further prompt, each sent by
    /// `send_further` with its number. The answer to the prompt and the states come in no fixed
    /// order, so an `idle` counts once the prompt was accepted or the agent said it was working;
    /// one before is left over from before.
    async fn end<Request>(
        self,
        begins: TurnBegins<Request>,
        send_further: impl Fn(usize, FurtherPrompt) -> Result<(), agent_client_protocol::Error>,
    ) -> Result<StopReason, Error>
    where
        Request: Future<Output = Result<v2::PromptResponse, agent_client_protocol::Error>>,
    {
        let mut end = TurnEnd::default();
        let mut sent = 0;
        let request = match begins {
            TurnBegins::Prompted(request) => Some(request),
            TurnBegins::TakenUp => None,
            TurnBegins::Told(further) => {
                sent += 1;
                end.prompted(sent);
                // The agent is idle, and stays so if it does not take the prompt in.
                end.idle(v2::IdleStateUpdate::new());
                send_further(sent, further)?;
                None
            }
        };
        let mut accepted = request.is_none();
        let mut working = request.is_none();
        let request = async {
            match request {
                Some(request) => request.await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(request);
        let mut stop = None;
        loop {
            tokio::select! {
                response = &mut request, if !accepted => {
                    response?;
                    accepted = true;
                    self.shared.accept();
                }
                Some(event) = self.events.recv() => match event {
                    TurnEvent::State(state) => match self.shared.take_in(state) {
                        v2::StateUpdate::Idle(idle) => {
                            if accepted || working {
                                stop = end.idle(idle);
                            }
                        }
                        v2::StateUpdate::Running(_)
                        | v2::StateUpdate::RequiresAction(_)
                        | v2::StateUpdate::Unknown(_)
                        | v2::StateUpdate::Other(_)
                        | _ => working = true,
                    },
                    TurnEvent::Inserted(message) => {
                        end.inserted(&message.0);
                    }
                    TurnEvent::Answered(AnsweredPrompt { number, result, reply }) => {
                        stop = end.answered(&number, match &result {
                            Ok(message) => Answer::Inserted(&message.0),
                            Err(_) => Answer::NotInserted,
                        });
                        // Told before the turn ends, so that who sent it knows by then.
                        let _ = reply.send(result.map(drop).map_err(NotInserted::Refused));
                    }
                },
                Some(further) = self.further.recv(), if stop.is_none() => {
                    if *self.shared.cancel.borrow() == self.cancels_before {
                        sent += 1;
                        end.prompted(sent);
                        send_further(sent, further)?;
                    } else {
                        let _ = further.reply.send(Err(NotInserted::NoTurn));
                    }
                }
                else => return Err(Error::Ended),
            }
            if accepted && let Some(idle) = stop.take() {
                return stop_of(idle);
            }
        }
    }
}

async fn open_v2(
    connection: &acp_v2::ConnectionTo<Agent>,
    driver: &Driver,
    shared: &Shared,
) -> Result<Opened, Error> {
    let directory = driver.directory.clone();
    let (session_id, options) = match &driver.opening {
        Opening::New => {
            let session = connection
                .send_request(v2::NewSessionRequest::new(directory))
                .block_task()
                .await?;
            shared.opened(&session.session_id.0);
            (session.session_id, session.config_options)
        }
        // Nothing is replayed, so there is no `replay_complete` to wait for.
        Opening::Resume(AgentSessionId(id)) => {
            let session_id = v2::SessionId::new(id.clone());
            shared.opened(id);
            let resumed = connection
                .send_request(v2::ResumeSessionRequest::new(session_id.clone(), directory))
                .block_task()
                .await?;
            (session_id, resumed.config_options)
        }
    };
    let options = model_options_v2(&options);
    let mut current = current_model(&options);
    if let Some(wanted) = &driver.model {
        let (option, value) = choose_model(&options, wanted)?;
        let set = connection
            .send_request(v2::SetSessionConfigOptionRequest::new(
                session_id.clone(),
                option,
                value.as_str(),
            ))
            .block_task()
            .await?;
        current = current_model(&model_options_v2(&set.config_options)).or(Some(value));
    }
    Ok(Opened {
        session: AgentSessionId(session_id.0.to_string()),
        model: current,
        protocol: Protocol::V2,
    })
}

/// A running agent with one ACP session, which is prompted turn after turn and keeps its context
/// between them. Dropping it stops the agent.
pub struct Conversation {
    session: AgentSessionId,
    /// The current value of the agent's model option once the session opened and the model
    /// was set; `None` when the agent has no model option.
    model: Option<String>,
    protocol: Protocol,
    turns: mpsc::Sender<Turn>,
    further: mpsc::Sender<FurtherPrompt>,
    unprompted: mpsc::UnboundedReceiver<Unprompted>,
    shared: Arc<Shared>,
    task: AgentTask,
}

/// How the agent's work after a turn came to rest, as [`Conversation::settle`] waits for it.
#[derive(Debug)]
pub enum Settled {
    /// Nothing runs in the background besides the work that was kept, or the agent does not say.
    Idle,
    /// The agent took up a turn by itself, as a v2 agent may once its background work is done, or
    /// one of the [`FurtherPrompts`] began it, which ended so, with what the agent said in it.
    Turn(StopReason, String),
    /// Only background work ran for the whole limit: what of it runs besides the work that was
    /// kept.
    Lingering(Vec<BackgroundWork>),
}

impl Conversation {
    /// Starts the agent and opens the session, ready for the first prompt.
    pub async fn start<W: Write + Send + 'static>(launch: Launch<W>) -> Result<Self, Error> {
        let (turns, incoming) = mpsc::channel::<Turn>(1);
        let (further, incoming_further) = mpsc::channel(1);
        let (opened, opening) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        let (unprompted, unprompted_turns) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            transcript: TranscriptWriter::new(
                Box::new(launch.transcript) as Box<dyn Write + Send>,
                launch.scrubber,
            ),
            heard_at: Mutex::new(tokio::time::Instant::now()),
            last_sent: Mutex::new(None),
            asking: AtomicUsize::new(0),
            requires_action: AtomicBool::new(false),
            session: Mutex::new(None),
            said: Mutex::new(String::new()),
            calls: AtomicU64::new(0),
            tool_calls: Mutex::new(HashSet::new()),
            tracked: Mutex::new(Tracked::default()),
            background: watch::Sender::new(Background::Unreported),
            unaccepted: AtomicBool::new(false),
            replaying: AtomicBool::new(false),
            cancel: watch::Sender::new(0),
            accepted: watch::Sender::new(0),
            blocks: watch::Sender::new(0),
        });
        let driver = Arc::new(tokio::sync::Mutex::new(Driver {
            opening: launch.opening,
            model: launch.model,
            directory: launch.directory,
            silence_limit: launch.silence_limit,
            turns: incoming,
            further: incoming_further,
            opened: Some(opened),
            done: Some(done),
            unprompted,
        }));
        let recorder = Arc::clone(&shared);
        let record = Arc::new(move |line: &str, direction: LineDirection| {
            let entry =
                TranscriptEntry::from_line(Timestamp::now(), Direction::from(direction), line);
            match entry.direction {
                Direction::FromAgent | Direction::AgentLog => recorder.hear(),
                Direction::ToAgent | Direction::Wf => {}
            }
            if recorder.replaying.load(Ordering::SeqCst)
                && entry.message["method"] == "session/update"
            {
                return;
            }
            recorder.transcript.record(entry);
        });
        let command = launch.agent;
        let start_agent = move || {
            let record = Arc::clone(&record);
            spawned(command.clone()).with_debug(move |line, direction| record(line, direction))
        };
        let permissions = launch.permissions;
        let connected = Arc::clone(&shared);
        let protocol = launch.protocol;

        let task = tokio::spawn(async move {
            let shared = connected;
            let connection: agent_client_protocol::BoxFuture<'_, _> = match protocol {
                Protocol::V1 => Box::pin(
                    client_v1(Arc::clone(&shared), driver, permissions).connect_to(start_agent()),
                ),
                Protocol::V2 => {
                    let (v1_shared, v1_driver, v1_permissions) = (
                        Arc::clone(&shared),
                        Arc::clone(&driver),
                        Arc::clone(&permissions),
                    );
                    let v2_shared = Arc::clone(&shared);
                    Box::pin(
                        Client
                            .protocol_connector()
                            .with_v1(move || {
                                client_v1(
                                    Arc::clone(&v1_shared),
                                    Arc::clone(&v1_driver),
                                    Arc::clone(&v1_permissions),
                                )
                            })
                            .with_v2(move || {
                                client_v2(
                                    Arc::clone(&v2_shared),
                                    Arc::clone(&driver),
                                    Arc::clone(&permissions),
                                )
                            })
                            .connect_to(start_agent),
                    )
                }
            };
            // The connection ends with its turns, or with the agent.
            let outcome = tokio::select! {
                ended = connection => ended.map_err(Error::from),
                Ok(outcome) = finished => outcome,
            };
            shared.transcript.finish()?;
            outcome
        });

        // Given up before it opened, the start drops the task and with it the agent.
        let mut task = AgentTask(Some(task));
        match opening.await {
            Ok(Ok(opened)) => Ok(Self {
                session: opened.session,
                model: opened.model,
                protocol: opened.protocol,
                turns,
                further,
                unprompted: unprompted_turns,
                shared,
                task,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                let finished = task.0.take().expect("the task is there until here").await;
                Err(match finished {
                    Ok(Err(error)) => error,
                    Ok(Ok(())) => Error::ExitedBeforeOpen,
                    Err(_) => Error::Panicked,
                })
            }
        }
    }

    /// The id the agent gave the session, to resume it by in a later conversation.
    pub fn session(&self) -> &AgentSessionId {
        &self.session
    }

    /// The model the session runs with, as the value of the agent's model option.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// The version of ACP the agent and wf agreed on.
    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// When the agent last sent something of its work in this conversation: text, a thought, a
    /// tool call or a plan. What it says of the session as it opens, such as its commands, does not
    /// count, as no model request comes with it. `None` when it sent nothing yet.
    pub fn last_sent(&self) -> Option<Timestamp> {
        *self
            .shared
            .last_sent
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Writes `entry`, a line of wf's own, into the transcript.
    pub fn record(&self, entry: TranscriptEntry) {
        self.shared.transcript.record(entry);
    }

    /// Writes lines of wf's own into the transcript, also while a turn runs.
    pub fn recorder(&self) -> Recorder {
        Recorder(Arc::clone(&self.shared))
    }

    /// Sends a prompt and waits for the turn to end.
    pub async fn prompt(&mut self, prompt: impl Into<String>) -> Result<StopReason, Error> {
        self.reply(prompt).await.map(|(stop, _)| stop)
    }

    /// Sends a prompt and waits for the turn to end, with what the agent said in it.
    pub async fn reply(
        &mut self,
        prompt: impl Into<String>,
    ) -> Result<(StopReason, String), Error> {
        let (reply, answer) = oneshot::channel();
        let turn = Turn {
            prompt: prompt.into(),
            reply,
            cancels_before: *self.shared.cancel.borrow(),
        };
        self.turns.send(turn).await.map_err(|_| Error::Ended)?;
        let reply = answer.await.map_err(|_| Error::Ended)?;
        // A turn the agent took up by itself ended before this one began.
        while self.unprompted.try_recv().is_ok() {}
        reply
    }

    /// What the agent runs in the background, as its latest state said (v2). It changes with
    /// each state, also between turns.
    pub fn background(&self) -> watch::Receiver<Background> {
        self.shared.background.subscribe()
    }

    /// Waits, after a turn, while the agent works on by itself: until nothing runs in the
    /// background any more besides `kept`, until the agent took up a turn by itself and ended it,
    /// or until only background work ran for `limit`. The wait for background work is not
    /// silence; a turn the agent takes up is, as a prompted one, and `limit` does not bound it.
    pub async fn settle(
        &mut self,
        kept: &[BackgroundWork],
        limit: Duration,
    ) -> Result<Settled, Error> {
        let mut background = self.shared.background.subscribe();
        let mut working = false;
        let lingered = tokio::time::sleep(limit);
        tokio::pin!(lingered);
        loop {
            tokio::select! {
                biased;
                unprompted = self.unprompted.recv() => match unprompted {
                    Some(Unprompted::Started) => working = true,
                    Some(Unprompted::Ended(ended)) => {
                        return ended.map(|(stop, said)| Settled::Turn(stop, said));
                    }
                    None => return Err(Error::Ended),
                },
                _ = background.wait_for(|background| background.besides(kept).is_empty()),
                    if !working =>
                {
                    return Ok(Settled::Idle);
                }
                () = &mut lingered, if !working => {
                    return Ok(Settled::Lingering(self.shared.background.borrow().besides(kept)));
                }
            }
        }
    }

    /// Asks the agent to stop the turn that is running. The turn then ends with
    /// [`StopReason::Cancelled`]. A permission request it waits on is answered `cancelled`: in
    /// v1 by wf at once, in v2 once the agent withdraws it. A cancel that comes while no turn
    /// runs cancels nothing.
    pub fn cancel(&self) -> CancelHandle {
        CancelHandle(Arc::clone(&self.shared))
    }

    /// Prompts the agent while a turn runs, from another task; `None` in v1, which takes one
    /// prompt at a time.
    pub fn further_prompts(&self) -> Option<FurtherPrompts> {
        match self.protocol {
            Protocol::V1 => None,
            Protocol::V2 => Some(FurtherPrompts(self.further.clone())),
        }
    }

    /// Counts the turns whose prompt the agent accepted. A prompt that is sent is not yet
    /// accepted, as the agent may never read it. In v2 the agent accepts it with its answer, in
    /// v1 with its first update that works on the turn, or its answer.
    pub fn accepted(&self) -> watch::Receiver<u64> {
        self.shared.accepted.subscribe()
    }

    /// Counts the blocks of tool calls that ended in the turns so far: the agent wrote text again
    /// after one or more tool calls, or made [`BLOCK_CALLS`] without text between them.
    pub fn blocks(&self) -> watch::Receiver<u64> {
        self.shared.blocks.subscribe()
    }

    /// Stops the agent and waits until it is gone, at most [`CLOSE_GRACE`]; an agent that takes
    /// longer is killed. A turn that still runs, as one the agent took up by itself, is cancelled,
    /// and so is what the agent runs in the background and lets wf cancel (v2).
    pub async fn close(mut self) -> Result<(), Error> {
        self.cancel().cancel();
        drop(self.turns);
        let task = self.task.0.take().expect("the task is there until closed");
        let abort = task.abort_handle();
        match tokio::time::timeout(CLOSE_GRACE, task).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::Panicked),
            Err(_) => {
                abort.abort();
                Err(Error::Killed)
            }
        }
    }
}

/// Cancels the turn of a conversation that is being prompted, from another task.
#[derive(Clone)]
pub struct CancelHandle(Arc<Shared>);

impl CancelHandle {
    pub fn cancel(&self) {
        self.0.cancel.send_modify(|cancels| *cancels += 1);
    }
}

/// Sends further prompts into the turn that runs (v2).
#[derive(Clone)]
pub struct FurtherPrompts(mpsc::Sender<FurtherPrompt>);

impl FurtherPrompts {
    /// Sends `prompt` into the turn that runs, prompted or taken up by the agent itself, and
    /// waits until the agent inserted it, which may be at once or later in the turn. The prompt
    /// belongs to that turn: [`Conversation::reply`] returns only once it is answered. While the
    /// agent is idle and only its background work runs, it begins a turn, which
    /// [`Conversation::settle`] waits for as for one the agent took up by itself.
    pub async fn send(&self, prompt: impl Into<String>) -> Result<(), NotInserted> {
        let (reply, answer) = oneshot::channel();
        let further = FurtherPrompt {
            prompt: prompt.into(),
            reply,
        };
        self.0.send(further).await.map_err(|_| NotInserted::Ended)?;
        answer.await.unwrap_or(Err(NotInserted::Ended))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_harnesses_have_commands() {
        let opencode = KnownHarness::from_name("opencode").unwrap().command();
        assert_eq!(opencode.arguments(), ["acp"]);
        assert!(KnownHarness::from_name("unknown").is_none());
        for harness in KnownHarness::ALL {
            assert_eq!(KnownHarness::from_name(harness.name()), Some(harness));
        }
    }

    fn rate_limit(message: &str) -> Error {
        let mut error = agent_client_protocol::Error::internal_error();
        error.message = message.to_string();
        error.data = Some(serde_json::json!({"errorKind": "rate_limit"}));
        Error::Protocol(error)
    }

    #[test]
    fn a_rate_limit_says_when_it_resets() {
        let now: Timestamp = "2026-10-19T17:32:00Z".parse().unwrap();
        let limit = rate_limit("You've hit your session limit · resets 7:50pm (Europe/Berlin)")
            .usage_limit(now)
            .expect("a rate limit");
        assert_eq!(
            limit.resets_at,
            Some("2026-10-19T17:50:00Z".parse().unwrap())
        );
        let tomorrow = rate_limit("limit · resets 7:50am (Europe/Berlin)")
            .usage_limit(now)
            .unwrap();
        assert_eq!(
            tomorrow.resets_at,
            Some("2026-10-20T05:50:00Z".parse().unwrap())
        );
        let unsaid = rate_limit("slow down").usage_limit(now).unwrap();
        assert_eq!(unsaid.resets_at, None);
    }

    #[test]
    fn midnight_and_noon_are_12am_and_12pm() {
        let now: Timestamp = "2026-10-19T17:32:00Z".parse().unwrap();
        assert_eq!(
            parse_reset("resets 12am (UTC)", now),
            Some("2026-10-20T00:00:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_reset("resets 12:30pm (UTC)", now),
            Some("2026-10-20T12:30:00Z".parse().unwrap())
        );
        assert_eq!(
            parse_reset(
                "resets 12:30pm (UTC)",
                "2026-10-19T11:00:00Z".parse().unwrap()
            ),
            Some("2026-10-19T12:30:00Z".parse().unwrap())
        );
    }

    #[test]
    fn a_reset_that_cannot_be_read_is_none() {
        let now: Timestamp = "2026-10-19T17:32:00Z".parse().unwrap();
        for message in [
            "limit reached",
            "resets soon",
            "resets 19:50",
            "resets 13pm (UTC)",
            "resets 0am (UTC)",
            "resets 7:75pm (UTC)",
            "resets x:50pm (UTC)",
        ] {
            assert_eq!(parse_reset(message, now), None, "{message}");
        }
    }

    #[test]
    fn a_reset_without_zone_is_in_the_machine_zone() {
        let now: Timestamp = "2026-10-19T17:32:00Z".parse().unwrap();
        let system = jiff::tz::TimeZone::system();
        let reset = parse_reset("resets 7:50pm", now).expect("a reset");
        let local = reset.to_zoned_datetime(system);
        assert_eq!((local.hour(), local.minute()), (19, 50));
        assert!(reset > now && reset <= now + std::time::Duration::from_secs(25 * 3600));
        assert_eq!(
            parse_reset("resets 7:50pm (Nowhere/Land)", now),
            Some(reset)
        );
    }

    #[test]
    fn other_errors_are_no_rate_limit() {
        let now: Timestamp = "2026-10-19T17:32:00Z".parse().unwrap();
        let mut error = agent_client_protocol::Error::internal_error();
        error.message = "resets 7:50pm".to_string();
        assert_eq!(Error::Protocol(error).usage_limit(now), None);
        assert_eq!(Error::Ended.usage_limit(now), None);
    }
}

#[cfg(test)]
mod model_tests {
    use agent_client_protocol::v1::schema::{SessionConfigSelect, SessionConfigSelectOption};

    use super::*;

    fn models() -> Vec<SessionConfigOption> {
        fn choice(value: &str, name: &str) -> SessionConfigSelectOption {
            SessionConfigSelectOption::new(value.to_string(), name.to_string())
        }
        fn select(current: &str, choices: Vec<SessionConfigSelectOption>) -> SessionConfigKind {
            SessionConfigKind::Select(SessionConfigSelect::new(current.to_string(), choices))
        }
        vec![
            SessionConfigOption::new(
                "effort",
                "Effort",
                select("low", vec![choice("haiku", "not a model")]),
            ),
            SessionConfigOption::new(
                "model",
                "Model",
                select(
                    "default",
                    vec![
                        choice("default", "Default"),
                        choice("sonnet", "Sonnet 5.5"),
                        choice("haiku", "Haiku 5.5"),
                    ],
                ),
            )
            .category(SessionConfigOptionCategory::Model),
        ]
    }

    #[test]
    fn a_model_is_found_by_value_or_by_name() {
        for wanted in ["haiku", "Haiku 5.5", "haiku 5.5"] {
            let (option, value) = choose_model(&model_options(&models()), wanted).unwrap();
            assert_eq!(option, "model");
            assert_eq!(value, "haiku");
        }
    }

    #[test]
    fn an_unknown_model_lists_what_the_agent_offers() {
        let Err(Error::UnknownModel { model, available }) =
            choose_model(&model_options(&models()), "claude-haiku-5-5")
        else {
            panic!("expected the model to be refused");
        };
        assert_eq!(model, "claude-haiku-5-5");
        assert_eq!(
            available,
            [
                "default (Default)",
                "sonnet (Sonnet 5.5)",
                "haiku (Haiku 5.5)"
            ]
        );
    }

    #[test]
    fn an_agent_without_a_model_option_offers_nothing() {
        assert!(matches!(
            choose_model(&[], "haiku"),
            Err(Error::UnknownModel { available, .. }) if available.is_empty()
        ));
    }
}
