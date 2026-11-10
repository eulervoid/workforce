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
    /// The prompts the session sent its agent.
    pub turns: u32,
    /// Turns whose response reported no tokens, or that ended without a response.
    pub turns_without_tokens: u32,
    /// Turns after which the harness reported no cost.
    pub turns_without_cost: u32,
    /// The time spent in turns, from each prompt to its response, in milliseconds: the time the
    /// agent worked, apart from the session's wall clock.
    pub turn_time_ms: u64,
    pub tool_calls: u32,
    /// Tool calls that ended failed, those denied included.
    pub failed_tool_calls: u32,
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
