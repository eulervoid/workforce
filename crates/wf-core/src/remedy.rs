//! What to do about an error, kept apart from what is wrong.
//!
//! An error's message says what is wrong and nothing else. Where the principal or an agent can do
//! something about it, the error has a `remedy()`, so that whoever shows the error decides how:
//! on lines of its own where there is room, after the message where there is one line.

use std::fmt;

use serde::{Deserialize, Serialize};

/// One thing to do, and the command that does it, if one does.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub what: String,
    pub command: Option<String>,
}

impl Step {
    pub fn new(what: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            command: None,
        }
    }

    pub fn run(what: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            what: what.into(),
            command: Some(command.into()),
        }
    }
}

/// What to do about an error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Remedy {
    Do(Step),
    /// Several steps, one after the other, `to` reach something: `move it to this version`.
    InOrder {
        to: String,
        steps: Vec<Step>,
    },
}

impl Remedy {
    pub fn new(what: impl Into<String>) -> Self {
        Self::Do(Step::new(what))
    }

    /// `command` does `what`.
    pub fn run(what: impl Into<String>, command: impl Into<String>) -> Self {
        Self::Do(Step::run(what, command))
    }

    pub fn in_order(to: impl Into<String>, steps: impl IntoIterator<Item = Step>) -> Self {
        Self::InOrder {
            to: to.into(),
            steps: steps.into_iter().collect(),
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.command {
            Some(command) => write!(formatter, "{}: `{command}`", self.what),
            None => formatter.write_str(&self.what),
        }
    }
}

/// All of it on one line, for a log or a message that has only one.
impl fmt::Display for Remedy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Do(step) => write!(formatter, "{step}"),
            Self::InOrder { to, steps } => {
                write!(formatter, "to {to}:")?;
                for (index, step) in steps.iter().enumerate() {
                    let separator = if index == 0 { "" } else { "," };
                    write!(formatter, "{separator} {}. {step}", index + 1)?;
                }
                Ok(())
            }
        }
    }
}

/// An error that is only told, never matched on, with what to do about it.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{problem}")]
pub struct Advised {
    pub problem: String,
    pub remedy: Remedy,
}

impl Advised {
    pub fn new(problem: impl Into<String>, remedy: Remedy) -> Self {
        Self {
            problem: problem.into(),
            remedy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remedy_fits_on_one_line() {
        assert_eq!(
            Remedy::run("start it", "wf daemon start").to_string(),
            "start it: `wf daemon start`"
        );
        assert_eq!(
            Remedy::in_order(
                "get it back",
                [
                    Step::new("move it away"),
                    Step::run("import", "wf import a")
                ]
            )
            .to_string(),
            "to get it back: 1. move it away, 2. import: `wf import a`"
        );
    }
}
