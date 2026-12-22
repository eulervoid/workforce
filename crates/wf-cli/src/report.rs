//! How an error is told to the principal and to agents: what is wrong first, then what it is
//! about, its causes and what to do about it, each on lines of its own.

use wf_core::id::{HashId, WorkforceId};
use wf_core::remedy::{Advised, Remedy, Step};
use wf_daemon::Failure;

/// The most columns an error and its causes take together on one line; longer ones are told on
/// a line each.
const ONE_LINE: usize = 100;

/// `problem` as an error that says what to do about it.
pub fn advised(problem: impl Into<String>, remedy: Remedy) -> anyhow::Error {
    Advised::new(problem, remedy).into()
}

/// What an archived item, a `task` or a `bundle`, refuses.
pub fn archived(kind: &str, id: &impl HashId) -> anyhow::Error {
    let id = id.short();
    advised(
        format!("#{id} is archived"),
        Remedy::run("unarchive it first", format!("wf {kind} unarchive {id}")),
    )
}

/// Why a workforce cannot be read, by the daemon or from its store.
#[derive(Debug, thiserror::Error)]
#[error("{failure}")]
pub struct WorkforceUnreadable {
    pub workforce: WorkforceId,
    /// The file, as seen from the current directory, or the variable that names the workforce.
    pub named_by: String,
    #[source]
    pub failure: Failure,
}

/// An error taken apart into what is told on its own.
pub struct Report {
    problem: String,
    causes: Vec<String>,
    /// The workforce it is about, and what names it, when that could be another than meant.
    workforce: Option<(String, String)>,
    remedy: Option<Remedy>,
}

impl Report {
    pub fn of(error: &anyhow::Error) -> Self {
        let mut causes = wf_core::error_messages(error.as_ref());
        Self {
            problem: causes.remove(0),
            causes,
            workforce: error
                .downcast_ref::<WorkforceUnreadable>()
                .map(|unreadable| (unreadable.workforce.short(), unreadable.named_by.clone())),
            // An `Advised` added as context is no error of the chain by itself.
            remedy: error
                .downcast_ref::<Advised>()
                .map(|advised| advised.remedy.clone())
                .or_else(|| wf_daemon::remedy_of(error.as_ref())),
        }
    }

    /// What is wrong on the first line, and a block of lines for each thing more there is to say.
    pub fn text(&self) -> String {
        let (first, causes) = self.told_causes();
        let mut blocks = vec![first];
        if !causes.is_empty() {
            blocks.push(labelled("because", causes));
        }
        if let Some((workforce, named_by)) = &self.workforce {
            blocks.push(format!("  workforce  {workforce}, from {named_by}"));
        }
        if let Some(remedy) = &self.remedy {
            let lines: Vec<String> = remedy_lines(remedy)
                .into_iter()
                .map(|line| format!("  {line}"))
                .collect();
            blocks.push(lines.join("\n"));
        }
        blocks.join("\n\n")
    }

    /// The same without empty lines or the workforce, for the footer of the dashboard, which
    /// shows only one.
    pub fn footer(&self) -> String {
        let (first, causes) = self.told_causes();
        let remedy = self.remedy.iter().flat_map(remedy_lines);
        std::iter::once(first)
            .chain(causes.iter().map(|cause| format!("because {cause}")))
            .chain(remedy)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// All of it on one line: `problem: cause; what to do`.
    pub fn line(&self) -> String {
        let mut line = self.chain();
        if let Some(remedy) = &self.remedy {
            line.push_str(&format!("; {remedy}"));
        }
        line
    }

    fn chain(&self) -> String {
        let mut chain = self.problem.clone();
        for cause in &self.causes {
            chain.push_str(&format!(": {cause}"));
        }
        chain
    }

    /// The first line, and the causes that do not fit on it.
    fn told_causes(&self) -> (String, &[String]) {
        let chain = self.chain();
        if chain.chars().count() <= ONE_LINE && !chain.contains('\n') {
            (chain, &[])
        } else {
            (self.problem.clone(), &self.causes)
        }
    }
}

/// `  label  first`, with what follows under the first.
fn labelled(label: &str, lines: &[String]) -> String {
    let indent = " ".repeat(label.len() + 4);
    let text = lines.join("\n").replace('\n', &format!("\n{indent}"));
    format!("  {label}  {text}")
}

fn remedy_lines(remedy: &Remedy) -> Vec<String> {
    let line = |step: &Step| match &step.command {
        Some(command) => format!("{}:  {command}", step.what),
        None => step.what.clone(),
    };
    match remedy {
        Remedy::Do(step) => vec![line(step)],
        Remedy::InOrder { to, steps } => std::iter::once(format!("to {to}:"))
            .chain(
                steps
                    .iter()
                    .enumerate()
                    .map(|(index, step)| format!("  {}. {}", index + 1, line(step))),
            )
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, anyhow};

    use super::*;

    #[test]
    fn a_short_error_stays_on_one_line() {
        let error = anyhow!("not found").context("opening old.jsonl");
        assert_eq!(Report::of(&error).text(), "opening old.jsonl: not found");
    }

    #[test]
    fn a_long_chain_is_told_a_cause_a_line() {
        let long = "b".repeat(ONE_LINE);
        let error = anyhow!("innermost").context(long.clone()).context("outer");
        assert_eq!(
            Report::of(&error).text(),
            format!("outer\n\n  because  {long}\n           innermost")
        );
    }

    #[test]
    fn what_to_do_is_on_a_line_of_its_own() {
        let error = advised(
            "it does not run",
            Remedy::run("start it", "wf daemon start"),
        );
        let report = Report::of(&error);
        assert_eq!(
            report.text(),
            "it does not run\n\n  start it:  wf daemon start"
        );
        assert_eq!(
            report.footer(),
            "it does not run\nstart it:  wf daemon start"
        );
        assert_eq!(
            report.line(),
            "it does not run; start it: `wf daemon start`"
        );
    }

    #[test]
    fn advice_given_as_context_is_told_with_the_cause() {
        let failed: anyhow::Result<()> = Err(anyhow!("denied"));
        let error = failed
            .context(Advised::new("not written", Remedy::new("run it again")))
            .unwrap_err();
        assert_eq!(
            Report::of(&error).text(),
            "not written: denied\n\n  run it again"
        );
    }
}
