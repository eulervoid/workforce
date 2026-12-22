//! What a session used, as the daemon that ran it counted it from its transcript (SPEC §13).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// What a session used over all its turns and connections, as its harness reported it. Nothing in
/// it is estimated by wf: what the harness leaves out is counted as left out.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// The version of the counting that made it, so that a fixed count can be written again for
    /// sessions an older one counted.
    pub counting: u32,
    /// The tokens of each model, one entry per model, in the order the harness first named them.
    pub tokens: Vec<ModelTokens>,
    /// The cost in each currency, an ISO 4217 code such as `USD`, in millionths of its unit. The
    /// harness's own figure, such as Claude Code's estimate at list price, not what was paid.
    pub cost: BTreeMap<String, u64>,
    /// The turns of the session: one for each prompt it sent its agent, and one for each its agent
    /// took up by itself.
    pub turns: u32,
    /// Turns whose end reported no tokens, or that ended with their connection.
    pub turns_without_tokens: u32,
    /// Turns after which the harness reported no cost.
    pub turns_without_cost: u32,
    /// The time spent in turns, from the start of each to its end, in milliseconds: the time the
    /// agent worked, apart from the session's wall clock.
    pub turn_time_ms: u64,
    pub tool_calls: u32,
    /// Tool calls that ended failed, those denied included.
    pub failed_tool_calls: u32,
}

/// Where the time in a session's turns went: the time its tool calls ran, from the call to its
/// end, within turns. The rest of the turn time is the model's: the harness does not say how much
/// of it was thinking and how much writing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolTime {
    /// The version of the counting that made it, the same as that of the [`Usage`] counted with
    /// it.
    pub counting: u32,
    /// The time any tool call ran, in milliseconds: calls that ran at the same time count once.
    pub total_ms: u64,
    /// The time calls of each kind ran, each kind counted as `total_ms` is. Kinds that ran at the
    /// same time each count it, so these can sum to more than `total_ms`.
    pub by_kind: BTreeMap<ToolKind, u64>,
    /// The time `execute` calls ran, by the command they ran: its program, with the subcommand
    /// for `cargo` and `wf` (`cargo test`, `git`, `wf work submit`), each counted as `total_ms`
    /// is. Calls that do not say their command are only in `by_kind`.
    pub by_command: BTreeMap<String, u64>,
}

/// What a tool call does, as ACP's `ToolKind` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    /// A call that names no kind, or one this version of wf does not know.
    Other,
}

impl ToolKind {
    pub fn name(self) -> &'static str {
        match self {
            ToolKind::Read => "read",
            ToolKind::Edit => "edit",
            ToolKind::Delete => "delete",
            ToolKind::Move => "move",
            ToolKind::Search => "search",
            ToolKind::Execute => "execute",
            ToolKind::Think => "think",
            ToolKind::Fetch => "fetch",
            ToolKind::SwitchMode => "switch_mode",
            ToolKind::Other => "other",
        }
    }
}

/// The tokens one model used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelTokens {
    /// The model as the harness names it; `None` when it does not say.
    pub model: Option<String>,
    pub tokens: Tokens,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub thought: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    /// All the tokens, of every kind.
    pub fn sum(&self) -> u64 {
        [
            self.input,
            self.output,
            self.thought,
            self.cache_read,
            self.cache_write,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }

    pub fn add(&mut self, other: Tokens) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.thought = self.thought.saturating_add(other.thought);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

impl Usage {
    /// Adds `tokens` to those of `model`.
    pub fn add_tokens(&mut self, model: Option<&str>, tokens: Tokens) {
        match self
            .tokens
            .iter_mut()
            .find(|entry| entry.model.as_deref() == model)
        {
            Some(entry) => entry.tokens.add(tokens),
            None => self.tokens.push(ModelTokens {
                model: model.map(str::to_owned),
                tokens,
            }),
        }
    }

    /// The tokens of all models together.
    pub fn total_tokens(&self) -> Tokens {
        let mut total = Tokens::default();
        for entry in &self.tokens {
            total.add(entry.tokens);
        }
        total
    }
}
