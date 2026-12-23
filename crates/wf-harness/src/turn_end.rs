//! When an ACP v2 turn is over that takes further prompts while it runs.

/// The end of a v2 turn: it is over once the agent is idle and no further prompt of the turn is
/// unanswered. An `idle` that comes while one is may be followed by more work, as when the agent
/// held the prompt until then, so it is kept until the prompt is answered: it ends the turn unless
/// the agent inserted the prompt after it, which sets the agent to work again.
///
/// ACP gives the answer to a prompt no fixed order among the updates, so it may come after the
/// `idle` of the work on it. The `user_message` of the prompt, which the answer names, says when it
/// was inserted: an agent must send one, and never before the insertion.
#[derive(Debug)]
pub struct TurnEnd<Prompt, Idle> {
    unanswered: Vec<Prompt>,
    /// The user messages the agent inserted so far, by id.
    messages: Vec<String>,
    /// The latest `idle` that nothing was inserted after.
    idle: Option<Idle>,
}

/// How the agent answered a further prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer<'a> {
    /// It inserted the prompt as the user message with this id.
    Inserted(&'a str),
    NotInserted,
}

impl<Prompt, Idle> Default for TurnEnd<Prompt, Idle> {
    fn default() -> Self {
        Self {
            unanswered: Vec::new(),
            messages: Vec::new(),
            idle: None,
        }
    }
}

impl<Prompt: PartialEq, Idle> TurnEnd<Prompt, Idle> {
    /// A further prompt was sent.
    pub fn prompted(&mut self, prompt: Prompt) {
        self.unanswered.push(prompt);
    }

    /// The agent inserted the user message `message`; it may say so more than once.
    /// Returns whether this is the first time.
    pub fn inserted(&mut self, message: &str) -> bool {
        let is_new = !self.messages.iter().any(|inserted| inserted == message);
        if is_new {
            self.messages.push(message.to_owned());
            self.idle = None;
        }
        is_new
    }

    /// The agent answered `prompt`; the `idle` the turn ended with, when it is over now.
    pub fn answered(&mut self, prompt: &Prompt, answer: Answer<'_>) -> Option<Idle> {
        self.unanswered.retain(|unanswered| unanswered != prompt);
        if let Answer::Inserted(message) = answer {
            self.inserted(message);
        }
        if self.unanswered.is_empty() {
            self.idle.take()
        } else {
            None
        }
    }

    /// The agent went idle; gives `idle` back when the turn is over now.
    pub fn idle(&mut self, idle: Idle) -> Option<Idle> {
        if self.unanswered.is_empty() {
            return Some(idle);
        }
        self.idle = Some(idle);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_without_an_unanswered_prompt_ends_as_the_agent_goes_idle() {
        let mut end = TurnEnd::default();
        end.prompted(1);
        assert_eq!(end.answered(&1, Answer::Inserted("m1")), None);
        assert_eq!(end.idle("done"), Some("done"));
    }

    #[test]
    fn a_prompt_held_until_the_agent_is_idle_goes_on_with_the_turn() {
        let mut end = TurnEnd::default();
        end.prompted(1);
        assert_eq!(end.idle("first"), None);
        assert_eq!(end.answered(&1, Answer::Inserted("m1")), None);
        assert_eq!(end.idle("second"), Some("second"));
    }

    #[test]
    fn a_turn_that_is_idle_ends_once_its_last_prompt_was_not_inserted() {
        let mut end = TurnEnd::default();
        end.prompted(1);
        end.prompted(2);
        assert_eq!(end.idle("cancelled"), None);
        assert_eq!(end.answered(&1, Answer::NotInserted), None);
        assert_eq!(end.answered(&2, Answer::NotInserted), Some("cancelled"));
    }

    #[test]
    fn an_answer_that_comes_after_the_work_on_its_prompt_ends_the_turn() {
        let mut end = TurnEnd::default();
        end.prompted(1);
        assert_eq!(end.idle("first"), None);
        end.inserted("m1");
        assert_eq!(end.idle("second"), None);
        assert_eq!(end.answered(&1, Answer::Inserted("m1")), Some("second"));
    }

    #[test]
    fn a_message_inserted_before_another_prompt_does_not_stand_for_it() {
        let mut end = TurnEnd::default();
        end.prompted(1);
        end.prompted(2);
        end.inserted("m1");
        assert_eq!(end.idle("first"), None);
        assert_eq!(end.answered(&1, Answer::Inserted("m1")), None);
        assert_eq!(end.answered(&2, Answer::Inserted("m2")), None);
        assert_eq!(end.idle("second"), Some("second"));
    }
}
