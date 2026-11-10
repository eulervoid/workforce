//! What a session used, read from the ACP lines of its transcript.
//!
//! The harnesses report it each in their own way, and this is the one place that knows how:
//! - Tokens come with the response to each prompt. Claude puts them in `usage`, which leaves out
//!   side models such as haiku, and every model in `_meta.quota.model_usage`, which is read
//!   first. Gemini puts them only in `_meta.quota.token_count`. Codex sends none. opencode sends
//!   only the last model request of the turn (anomalyco/opencode#46092), an undercount, so its
//!   tokens are counted as not reported.
//! - Cost comes in `usage_update`, as what the connection cost so far: it starts again from zero
//!   when a resume starts a new agent process. What a session cost is the sum of the last cost of
//!   each connection.

use std::collections::{BTreeMap, BTreeSet};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use serde_json::Value;
use wf_core::usage::{Tokens, Usage};

use crate::permission::{Decision, Permission};
use crate::transcript::{Direction, TranscriptEntry};

/// The version of the counting below. Counting the same transcript in another way, such as after
/// a fix, takes a higher one, so that daemons count the sessions an older one counted again.
pub const COUNTING: u32 = 1;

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

/// What the session used over the transcript `entries`, in order.
pub fn count<'a>(entries: impl IntoIterator<Item = &'a TranscriptEntry>) -> Usage {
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
    /// The prompt whose response is awaited: its request id, when it was sent, and whether a cost
    /// came since.
    turn: Option<OpenTurn>,
    /// The latest cost of the connection, by currency.
    connection_cost: BTreeMap<String, f64>,
    /// Whether the agent of the connection reports fewer tokens than it used, so that its tokens
    /// count as not reported.
    undercounts_tokens: bool,
    /// When the latest entry came, so that a turn the connection left open ends there.
    last_at: Option<Timestamp>,
    calls: BTreeSet<String>,
    failed_calls: BTreeSet<String>,
}

struct OpenTurn {
    request: Value,
    since: Timestamp,
    cost_reported: bool,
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
                    self.undercounts_tokens = false;
                }
                Some("session/prompt") => {
                    self.close_open_turn();
                    self.usage.turns += 1;
                    self.turn = Some(OpenTurn {
                        request: message["id"].clone(),
                        since: entry.at,
                        cost_reported: false,
                    });
                }
                Some(_) | None => {}
            },
            Direction::FromAgent => match method {
                Some("session/update") => self.update(&message["params"]["update"]),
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
        self.last_at = Some(entry.at);
    }

    fn update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("tool_call" | "tool_call_update") => {
                let Some(call) = update["toolCallId"].as_str() else {
                    return;
                };
                self.calls.insert(call.to_owned());
                if update["status"] == "failed" {
                    self.failed_calls.insert(call.to_owned());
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
            Some(_) | None => {}
        }
    }

    /// A response: to `initialize`, it names the agent; to the prompt of the open turn, it ends
    /// the turn, with the tokens it reports.
    fn response(&mut self, at: Timestamp, message: &Value) {
        if let Some(agent) = message["result"]["agentInfo"]["name"].as_str() {
            self.undercounts_tokens = agent.to_lowercase().contains("opencode");
        }
        let answers_turn = self
            .turn
            .as_ref()
            .is_some_and(|turn| turn.request == message["id"]);
        if !answers_turn {
            return;
        }
        let reported = !self.undercounts_tokens && self.tokens(&message["result"]);
        self.close_turn(at, reported);
    }

    /// Adds the tokens a prompt response `result` reports, and returns whether it reported any.
    fn tokens(&mut self, result: &Value) -> bool {
        let quota = &result["_meta"]["quota"];
        if let Some(models) = quota["model_usage"].as_array() {
            for model in models {
                if let Ok(count) = QuotaCount::deserialize(&model["token_count"]) {
                    self.usage.add_tokens(model["model"].as_str(), count.into());
                }
            }
            return !models.is_empty();
        }
        if let Ok(usage) = PromptUsage::deserialize(&result["usage"]) {
            self.usage.add_tokens(None, usage.into());
            return true;
        }
        if let Ok(count) = QuotaCount::deserialize(&quota["token_count"]) {
            self.usage.add_tokens(None, count.into());
            return true;
        }
        false
    }

    fn close_turn(&mut self, at: Timestamp, tokens_reported: bool) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        let elapsed = at.duration_since(turn.since);
        if elapsed.is_positive() {
            self.turn_time += elapsed;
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

    fn finish(mut self) -> Usage {
        self.close_connection();
        self.usage.counting = COUNTING;
        self.usage.turn_time_ms = u64::try_from(self.turn_time.as_millis()).unwrap_or(u64::MAX);
        self.usage.tool_calls = saturating_u32(self.calls.len());
        self.usage.failed_tool_calls = saturating_u32(self.failed_calls.len());
        self.usage
    }
}

/// Whole millionths of `amount`; nothing for an amount that is not a positive number.
fn micros(amount: f64) -> u64 {
    // `as` saturates, and makes NaN zero.
    (amount * 1_000_000.0).round() as u64
}

fn saturating_u32(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// `PromptResponse.usage` of ACP.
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
