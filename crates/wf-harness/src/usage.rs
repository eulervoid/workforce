//! What a session used, read from the ACP lines of its transcript.
//!
//! The harnesses report it each in their own way, and this is the one place that knows how:
//! - A turn ends, in ACP v1, with the response to its prompt; in v2, with the `idle`
//!   `state_update` of the prompted session after it, and the response only accepts the prompt,
//!   unless it is an error. A v2 agent also takes up a turn by itself, as once background work
//!   completes: the prompted session says it is `running` outside a turn, and its next `idle`
//!   ends that turn. A subagent's session goes `idle` and `running` too, which neither ends nor
//!   starts a turn; neither does an `idle` without a turn, as a resumed session sends, so its
//!   tokens are not counted again. A prompt sent while a v2 turn runs belongs to that turn, which
//!   ends once the session is idle and every such prompt is answered (`TurnEnd`).
//! - Tokens come with the end of each turn: in v1 in the response, in v2 in the `idle` update,
//!   in the same fields. Claude puts them in `usage`, which leaves out
//!   side models such as haiku, and every model in `_meta.quota.model_usage`, which is read
//!   first. Gemini puts them only in `_meta.quota.token_count`. Codex sends none. opencode sends
//!   only the last model request of the turn (anomalyco/opencode#46092), an undercount, so its
//!   tokens are counted as not reported.
//! - Cost comes in `usage_update`, as what the connection cost so far: it starts again from zero
//!   when a resume starts a new agent process. What a session cost is the sum of the last cost of
//!   each connection.
//! - Time comes from the timestamps of the lines: a turn from its prompt, or its `running`, to its
//!   end, a tool call
//!   from the first update of its id (`tool_call`, or in v2 `tool_call_update`) to the one that
//!   says it `completed` or `failed`, its `kind` and, for `execute`, `rawInput.command` from any.
//!   A subagent's calls count for the session, whichever session they come with. The rest of a turn is the model's; no harness
//!   says how much of it was thinking and how much writing.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::Value;
use wf_core::usage::{Tokens, ToolKind, ToolTime, Usage};

use crate::Protocol;
use crate::permission::{Decision, Permission};
use crate::transcript::{Direction, TranscriptEntry};
use crate::turn_end::{Answer, TurnEnd};

/// The version of the counting below. Counting the same transcript in another way, such as after
/// a fix, takes a higher one, so that daemons count the sessions an older one counted again.
pub const COUNTING: u32 = 6;

mod command;
pub use command::WF_COMMAND_GROUPS;

/// An agent's `usage_update`: how full its context window is, and what the connection cost so far.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct UsageUpdate {
    /// Tokens in the context now.
    pub used: u64,
    /// Tokens the context window holds.
    pub size: u64,
    /// What the connection cost so far, when the agent says.
    pub cost: Option<Cost>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Cost {
    pub amount: f64,
    /// An ISO 4217 code, such as `USD`.
    pub currency: String,
}

impl UsageUpdate {
    /// The update in `update`, the `update` of a `session/update` notification, if it is one.
    pub fn parse(update: &Value) -> Option<Self> {
        if update["sessionUpdate"] != "usage_update" {
            return None;
        }
        Self::deserialize(update).ok()
    }
}

/// What a session used and where the time of its turns went, counted from one transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct Count {
    pub usage: Usage,
    pub tool_time: ToolTime,
}

/// What the session used over the transcript `entries`, in order.
pub fn count<'a>(entries: impl IntoIterator<Item = &'a TranscriptEntry>) -> Count {
    let mut counter = Counter::default();
    for entry in entries {
        counter.push(entry);
    }
    counter.finish()
}

#[derive(Default)]
struct Counter {
    usage: Usage,
    turn_time: SignedDuration,
    /// The version of ACP the connection speaks, which says how a turn ends.
    protocol: Protocol,
    /// The turn whose end is awaited.
    turn: Option<OpenTurn>,
    /// The session the connection prompted last, whose `running` outside a turn starts one in v2.
    prompted: Option<Value>,
    /// The latest cost of the connection, by currency.
    connection_cost: BTreeMap<String, f64>,
    /// Whether the agent of the connection reports fewer tokens than it used, so that its tokens
    /// count as not reported.
    undercounts_tokens: bool,
    /// When the latest entry other than a snapshot came, so that a turn the connection left open ends there.
    last_at: Option<Timestamp>,
    calls: BTreeSet<String>,
    failed_calls: BTreeSet<String>,
    /// The tool calls of the turns that ended, each within its turn.
    spans: Vec<CallSpan>,
}

struct OpenTurn {
    /// The id of the prompt request; none for a turn the agent took up by itself.
    request: Option<Value>,
    /// The session prompted, whose `idle` ends the turn in v2.
    session: Value,
    since: Timestamp,
    /// The prompts sent while it runs, by the id of their request, and when it went idle while one
    /// was unanswered (v2).
    end: TurnEnd<Value, Timestamp>,
    /// Whether every `idle` of the turn so far reported tokens (v2).
    tokens_reported: bool,
    cost_reported: bool,
    /// The tool calls made in the turn, by id.
    calls: BTreeMap<String, TurnCall>,
}

/// A tool call of the open turn.
struct TurnCall {
    /// When its input was whole: Claude sends the `tool_call` while the model still writes the
    /// input, with an empty `rawInput`, and the input in an update after. The time before is the
    /// model's.
    since: Timestamp,
    input_known: bool,
    /// When it `completed` or `failed`; a call without an end ends with its turn.
    until: Option<Timestamp>,
    kind: ToolKind,
    /// The key of its command, for an `execute` call that said it.
    command: Option<String>,
}

/// When a tool call ran, within its turn.
struct CallSpan {
    since: Timestamp,
    until: Timestamp,
    kind: ToolKind,
    command: Option<String>,
}

impl Counter {
    fn push(&mut self, entry: &TranscriptEntry) {
        let message = &entry.message;
        let method = message["method"].as_str();
        match entry.direction {
            Direction::ToAgent => match method {
                // A new agent process: what the last one left open will not be answered.
                Some("initialize") => {
                    self.close_connection();
                    self.prompted = None;
                    self.protocol = Protocol::V1;
                    self.undercounts_tokens = false;
                }
                Some("session/prompt") => {
                    let session = message["params"]["sessionId"].clone();
                    if self.protocol == Protocol::V2
                        && let Some(turn) = &mut self.turn
                        && turn.session == session
                    {
                        turn.end.prompted(message["id"].clone());
                        self.last_at = Some(entry.at);
                        return;
                    }
                    self.close_open_turn();
                    self.prompted = Some(session.clone());
                    self.open_turn(Some(message["id"].clone()), session, entry.at);
                }
                Some(_) | None => {}
            },
            Direction::FromAgent => match method {
                Some("session/update") => self.update(entry.at, &message["params"]),
                Some(_) => {}
                None => self.response(entry.at, message),
            },
            Direction::Wf => {
                let denied = serde_json::from_value::<Decision>(message["decision"].clone())
                    .is_ok_and(|decision| decision.permission == Permission::Deny);
                if denied && let Some(call) = message["toolCallId"].as_str() {
                    self.calls.insert(call.to_owned());
                    self.failed_calls.insert(call.to_owned());
                }
            }
            Direction::AgentLog => {}
        }
        // A snapshot says nothing of when the agent worked: the one of a session that an earlier
        // daemon left is taken by the next, maybe hours after.
        let is_snapshot = entry.direction == Direction::Wf && message["snapshot"].is_string();
        if !is_snapshot {
            self.last_at = Some(entry.at);
        }
    }

    /// A `session/update` notification with `params`.
    fn update(&mut self, at: Timestamp, params: &Value) {
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("tool_call" | "tool_call_update") => {
                let Some(call) = update["toolCallId"].as_str() else {
                    return;
                };
                self.calls.insert(call.to_owned());
                let ended = matches!(update["status"].as_str(), Some("completed" | "failed"));
                if update["status"] == "failed" {
                    self.failed_calls.insert(call.to_owned());
                }
                if let Some(turn) = &mut self.turn {
                    let timed = turn.calls.entry(call.to_owned()).or_insert(TurnCall {
                        since: at,
                        input_known: false,
                        until: None,
                        kind: ToolKind::Other,
                        command: None,
                    });
                    let input = &update["rawInput"];
                    let has_input = !input.is_null() && input != &Value::Object(Default::default());
                    if has_input && !timed.input_known {
                        timed.since = at;
                        timed.input_known = true;
                    }
                    if let Ok(kind) = ToolKind::deserialize(&update["kind"]) {
                        timed.kind = kind;
                    }
                    if let Some(command) = input["command"].as_str() {
                        timed.command = command::key(command);
                    }
                    if ended && timed.until.is_none() {
                        timed.until = Some(at);
                    }
                }
            }
            Some("usage_update") => {
                let Some(cost) = UsageUpdate::parse(update).and_then(|update| update.cost) else {
                    return;
                };
                self.connection_cost.insert(cost.currency, cost.amount);
                if let Some(turn) = &mut self.turn {
                    turn.cost_reported = true;
                }
            }
            Some("user_message" | "user_message_chunk") => {
                if let Some(turn) = &mut self.turn
                    && turn.session == params["sessionId"]
                    && let Some(message) = update["messageId"].as_str()
                {
                    turn.end.inserted(message);
                }
            }
            Some("state_update") if update["state"] == "running" => {
                let session = &params["sessionId"];
                let takes_up_turn = self.protocol == Protocol::V2
                    && self.turn.is_none()
                    && self.prompted.as_ref() == Some(session);
                if takes_up_turn {
                    self.open_turn(None, session.clone(), at);
                }
            }
            Some("state_update") if update["state"] == "idle" => {
                let ends_turn = match self.protocol {
                    Protocol::V1 => false,
                    Protocol::V2 => self
                        .turn
                        .as_ref()
                        .is_some_and(|turn| turn.session == params["sessionId"]),
                };
                if ends_turn {
                    let reported = !self.undercounts_tokens && self.tokens(update);
                    if let Some(turn) = &mut self.turn {
                        turn.tokens_reported &= reported;
                        if turn.end.idle(at).is_some() {
                            let reported = turn.tokens_reported;
                            self.close_turn(at, reported);
                        }
                    }
                }
            }
            Some(_) | None => {}
        }
    }

    /// A response: to `initialize`, it says the version of ACP and names the agent; to the prompt
    /// of the open turn, it ends the turn in v1, with the tokens it reports, and in v2 when it is
    /// an error.
    fn response(&mut self, at: Timestamp, message: &Value) {
        let result = &message["result"];
        if result["protocolVersion"] == 2 {
            self.protocol = Protocol::V2;
        }
        // `agentInfo` in v1, `info` in v2.
        if let Some(agent) = result["agentInfo"]["name"]
            .as_str()
            .or(result["info"]["name"].as_str())
        {
            self.undercounts_tokens = agent.to_lowercase().contains("opencode");
        }
        let answers_turn = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.request.as_ref() == Some(&message["id"]));
        if !answers_turn {
            self.further_answered(message);
            return;
        }
        match self.protocol {
            Protocol::V1 => {
                let reported = !self.undercounts_tokens && self.tokens(result);
                self.close_turn(at, reported);
            }
            Protocol::V2 if message["error"].is_null() => {}
            Protocol::V2 => self.close_turn(at, false),
        }
    }

    /// The answer to a prompt sent while the open turn runs, if `message` is one (v2): the turn
    /// ended when it went idle, if it did, unless the agent goes on with the prompt.
    fn further_answered(&mut self, message: &Value) {
        let Some(turn) = &mut self.turn else {
            return;
        };
        let answer = match message["result"]["messageId"].as_str() {
            Some(inserted) => Answer::Inserted(inserted),
            None => Answer::NotInserted,
        };
        if let Some(idle_at) = turn.end.answered(&message["id"], answer) {
            let reported = turn.tokens_reported;
            self.close_turn(idle_at, reported);
        }
    }

    /// Adds the tokens that `end`, a v1 prompt response `result` or a v2 `idle` update, reports,
    /// and returns whether it reported any.
    fn tokens(&mut self, end: &Value) -> bool {
        let quota = &end["_meta"]["quota"];
        if let Some(models) = quota["model_usage"].as_array() {
            for model in models {
                if let Ok(count) = QuotaCount::deserialize(&model["token_count"]) {
                    self.usage.add_tokens(model["model"].as_str(), count.into());
                }
            }
            return !models.is_empty();
        }
        if let Ok(usage) = PromptUsage::deserialize(&end["usage"]) {
            self.usage.add_tokens(None, usage.into());
            return true;
        }
        if let Ok(count) = QuotaCount::deserialize(&quota["token_count"]) {
            self.usage.add_tokens(None, count.into());
            return true;
        }
        false
    }

    fn open_turn(&mut self, request: Option<Value>, session: Value, since: Timestamp) {
        self.usage.turns += 1;
        self.turn = Some(OpenTurn {
            request,
            session,
            since,
            end: TurnEnd::default(),
            tokens_reported: true,
            cost_reported: false,
            calls: BTreeMap::new(),
        });
    }

    fn close_turn(&mut self, at: Timestamp, tokens_reported: bool) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        let elapsed = at.duration_since(turn.since);
        if elapsed.is_positive() {
            self.turn_time += elapsed;
        }
        for call in turn.calls.into_values() {
            let since = call.since.max(turn.since);
            let until = call.until.unwrap_or(at).min(at);
            if since < until {
                self.spans.push(CallSpan {
                    since,
                    until,
                    kind: call.kind,
                    command: call.command,
                });
            }
        }
        if !tokens_reported {
            self.usage.turns_without_tokens += 1;
        }
        if !turn.cost_reported {
            self.usage.turns_without_cost += 1;
        }
    }

    /// Ends the open turn without a response, at the latest entry.
    fn close_open_turn(&mut self) {
        if let Some(at) = self.last_at {
            self.close_turn(at, false);
        }
    }

    fn close_connection(&mut self) {
        self.close_open_turn();
        for (currency, amount) in std::mem::take(&mut self.connection_cost) {
            let total = self.usage.cost.entry(currency).or_default();
            *total = total.saturating_add(micros(amount));
        }
    }

    fn finish(mut self) -> Count {
        self.close_connection();
        self.usage.counting = COUNTING;
        self.usage.turn_time_ms = millis(self.turn_time);
        self.usage.tool_calls = saturating_u32(self.calls.len());
        self.usage.failed_tool_calls = saturating_u32(self.failed_calls.len());
        Count {
            usage: self.usage,
            tool_time: tool_time(&self.spans),
        }
    }
}

/// The time the calls of `spans` ran: all of them, those of each kind and those of each command,
/// each a union so that calls at the same time count once.
fn tool_time(spans: &[CallSpan]) -> ToolTime {
    let mut by_kind: BTreeMap<ToolKind, Vec<&CallSpan>> = BTreeMap::new();
    let mut by_command: BTreeMap<&str, Vec<&CallSpan>> = BTreeMap::new();
    for span in spans {
        by_kind.entry(span.kind).or_default().push(span);
        if span.kind == ToolKind::Execute
            && let Some(command) = &span.command
        {
            by_command.entry(command).or_default().push(span);
        }
    }
    ToolTime {
        counting: COUNTING,
        total_ms: union_ms(spans.iter()),
        by_kind: by_kind
            .into_iter()
            .map(|(kind, spans)| (kind, union_ms(spans)))
            .collect(),
        by_command: by_command
            .into_iter()
            .map(|(command, spans)| (command.to_owned(), union_ms(spans)))
            .collect(),
    }
}

/// The time covered by at least one of `spans`, in milliseconds.
fn union_ms<'a>(spans: impl IntoIterator<Item = &'a CallSpan>) -> u64 {
    let mut spans: Vec<(Timestamp, Timestamp)> = spans
        .into_iter()
        .map(|span| (span.since, span.until))
        .collect();
    spans.sort_unstable();
    let mut covered = SignedDuration::ZERO;
    let mut current: Option<(Timestamp, Timestamp)> = None;
    for (since, until) in spans {
        current = match current {
            Some((start, end)) if since <= end => Some((start, end.max(until))),
            Some((start, end)) => {
                covered += end.duration_since(start);
                Some((since, until))
            }
            None => Some((since, until)),
        };
    }
    if let Some((start, end)) = current {
        covered += end.duration_since(start);
    }
    millis(covered)
}

fn millis(duration: SignedDuration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Whole millionths of `amount`; nothing for an amount that is not a positive number.
fn micros(amount: f64) -> u64 {
    // `as` saturates, and makes NaN zero.
    (amount * 1_000_000.0).round() as u64
}

fn saturating_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// `PromptResponse.usage` of ACP v1, and `IdleStateUpdate.usage` of v2.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptUsage {
    input_tokens: u64,
    output_tokens: u64,
    thought_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
    cached_write_tokens: Option<u64>,
}

impl From<PromptUsage> for Tokens {
    fn from(usage: PromptUsage) -> Self {
        Tokens {
            input: usage.input_tokens,
            output: usage.output_tokens,
            thought: usage.thought_tokens.unwrap_or(0),
            cache_read: usage.cached_read_tokens.unwrap_or(0),
            cache_write: usage.cached_write_tokens.unwrap_or(0),
        }
    }
}

/// A `token_count` of `_meta.quota`, as Claude and Gemini send it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaCount {
    input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cached_write_tokens: Option<u64>,
}

impl From<QuotaCount> for Tokens {
    fn from(count: QuotaCount) -> Self {
        Tokens {
            input: count.input_tokens,
            output: count.output_tokens,
            thought: count.reasoning_output_tokens.unwrap_or(0),
            cache_read: count.cached_input_tokens.unwrap_or(0),
            cache_write: count.cached_write_tokens.unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests;
