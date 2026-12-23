//! What the policy leaves out of the history: with `[commits] attribution = "principal"` the
//! agents, with `[merge] task_reference = "omitted"` the tasks. Commit messages that name them are
//! refused at submission, and what the daemon writes as it lands work leaves them out.

use std::ops::Range;

use crate::event::CommentKind;
use crate::id::{CommentId, HashId, TaskId};
use crate::item::Task;
use crate::policy::{AttributionConfig, LandingConfig, TaskReferenceConfig};
use crate::refs::{self, Token};
use crate::resolve::MentionTarget;
use crate::session::CommitId;
use crate::state::State;

/// What the policy says about how work shows in the history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryConfig {
    pub attribution: AttributionConfig,
    pub landing: LandingConfig,
    pub task_reference: TaskReferenceConfig,
}

/// A commit of submitted work, as far as the history shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrittenCommit {
    pub id: CommitId,
    /// The name of its author.
    pub author: String,
    /// The name of its committer.
    pub committer: String,
    pub message: String,
}

/// A commit with something the policy leaves out of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedCommit {
    pub id: CommitId,
    pub subject: String,
    /// What its message has, as it is written there.
    pub in_message: Vec<String>,
    /// Whether an agent is its author or committer.
    pub by_agent: bool,
}

impl State {
    /// Those of `commits` that have something the policy leaves out of the history. `branch` is
    /// the branch of the task, which names it in the messages git writes for merges.
    pub fn refused_commits(&self, commits: &[WrittenCommit], branch: &str) -> Vec<RefusedCommit> {
        commits
            .iter()
            .filter_map(|commit| {
                let in_message = self.left_out_in(&commit.message, branch);
                let by_agent = self.history_config().attribution == AttributionConfig::Principal
                    && [&commit.author, &commit.committer]
                        .into_iter()
                        .any(|name| self.names_agent(name));
                (by_agent || !in_message.is_empty()).then(|| RefusedCommit {
                    id: commit.id,
                    subject: commit
                        .message
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_string(),
                    in_message,
                    by_agent,
                })
            })
            .collect()
    }

    /// What `text` has that the policy leaves out of the history, as it is written there, each
    /// once. `branch` is the branch of the task the text is about.
    pub fn left_out_in(&self, text: &str, branch: &str) -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for span in self.left_out_spans(text, branch) {
            let written = text[span].trim().to_string();
            if !found.contains(&written) {
                found.push(written);
            }
        }
        found
    }

    /// `text` without what the policy leaves out of the history. Lines that say nothing else go.
    pub fn without_left_out(&self, text: &str, branch: &str) -> String {
        text.lines()
            .filter_map(|line| {
                let spans = self.left_out_spans(line, branch);
                if spans.is_empty() {
                    return Some(line.to_string());
                }
                let kept = without_spans(line, &spans);
                kept.contains(char::is_alphanumeric).then_some(kept)
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Where `text` has what the policy leaves out, in order and apart from each other.
    fn left_out_spans(&self, text: &str, branch: &str) -> Vec<Range<usize>> {
        let mut spans: Vec<Range<usize>> = Vec::new();
        let without_agents = self.history_config().attribution == AttributionConfig::Principal;
        let without_tasks = self.history_config().task_reference == TaskReferenceConfig::Omitted;
        if without_agents {
            spans.extend(self.agent_co_authors(text));
        }
        if without_tasks {
            spans.extend(
                text.match_indices(branch)
                    .map(|(start, found)| start..start + found.len()),
            );
        }
        let resolver = without_tasks.then(|| self.resolver());
        for (span, token) in refs::find(text) {
            let left_out = match &token {
                Token::ItemRef(item) | Token::CommentRef { item, .. } => resolver
                    .as_ref()
                    .is_some_and(|resolver| resolver.item(item).is_ok()),
                Token::Mention(mention) => {
                    without_agents
                        && matches!(
                            self.mention(mention),
                            Some(MentionTarget::Agent(_) | MentionTarget::Session(_))
                        )
                }
            };
            if left_out {
                spans.push(span);
            }
        }
        spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
        let mut apart: Vec<Range<usize>> = Vec::new();
        for span in spans {
            if apart.last().is_none_or(|last| last.end <= span.start) {
                apart.push(span);
            }
        }
        apart
    }

    /// The `Co-Authored-By` trailers in `text` that credit a harness, as harnesses tell their
    /// agents to add: to a `noreply` address, or one named like the harness of an agent. The
    /// trailer of a person stays.
    fn agent_co_authors(&self, text: &str) -> Vec<Range<usize>> {
        const TRAILER: &str = "co-authored-by:";
        let mut start = 0;
        let mut found = Vec::new();
        for line in text.split_inclusive('\n') {
            let written = line.trim_end();
            let credits = written
                .get(..TRAILER.len())
                .is_some_and(|key| key.eq_ignore_ascii_case(TRAILER));
            if credits && self.is_harness_address(&written[TRAILER.len()..]) {
                found.push(start..start + written.len());
            }
            start += line.len();
        }
        found
    }

    /// Whether `Name <address>` has the address of a harness.
    fn is_harness_address(&self, co_author: &str) -> bool {
        let address = co_author
            .rsplit_once('<')
            .map_or(co_author, |(_, address)| address)
            .trim_end_matches('>')
            .trim()
            .to_ascii_lowercase();
        let Some((local, _)) = address.split_once('@') else {
            return false;
        };
        // GitHub writes the addresses of accounts as `<number>+<name>@users.noreply.github.com`.
        let name = local.rsplit_once('+').map_or(local, |(_, name)| name);
        matches!(name, "noreply" | "no-reply")
            || self
                .agents()
                .any(|(_, definition)| definition.harness.as_str() == name)
    }

    fn names_agent(&self, name: &str) -> bool {
        refs::find(name).iter().any(|(_, token)| match token {
            Token::Mention(mention) => matches!(
                self.mention(mention),
                Some(MentionTarget::Agent(_) | MentionTarget::Session(_))
            ),
            Token::ItemRef(_) | Token::CommentRef { .. } => false,
        })
    }

    /// What the policy says about the history; the defaults without a workforce.
    pub fn history_config(&self) -> HistoryConfig {
        self.policy()
            .map(|document| HistoryConfig {
                attribution: document.policy.commits.attribution,
                landing: document.policy.merge.landing,
                task_reference: document.policy.merge.task_reference,
            })
            .unwrap_or_default()
    }

    /// The message of the merge commit of `task`, whose branch is `branch`: `Merge #<task>:
    /// <title>`, or `Merge: <title>` when the history does not name tasks.
    pub fn merge_message(&self, task: &Task, branch: &str) -> String {
        let title = self.without_left_out(task.title(), branch);
        let merge = match self.history_config().task_reference {
            TaskReferenceConfig::Included => format!("Merge #{}", HashId::short(&task.id())),
            TaskReferenceConfig::Omitted => "Merge".to_string(),
        };
        if title.is_empty() {
            merge
        } else {
            format!("{merge}: {title}")
        }
    }

    /// The message of the one commit that `task` lands as when the policy squashes: what its
    /// agent `written`, and a trailer that names the task unless the history does not. Work
    /// without a message, as submitted before the policy squashed, has that of its merge.
    pub fn squash_message(&self, task: &Task, branch: &str, written: Option<&str>) -> String {
        let message = written
            .map(|written| self.without_left_out(written, branch))
            .filter(|message| !message.trim().is_empty());
        let Some(message) = message else {
            return self.merge_message(task, branch);
        };
        let message = message.trim();
        match self.history_config().task_reference {
            TaskReferenceConfig::Omitted => message.to_string(),
            TaskReferenceConfig::Included => {
                let separator = if ends_with_trailers(message) {
                    "\n"
                } else {
                    "\n\n"
                };
                format!("{message}{separator}Task: #{}", HashId::short(&task.id()))
            }
        }
    }

    /// The comment with the message for the squashed commit of the latest submission of `task`.
    pub fn commit_message_comment(&self, task: TaskId) -> Option<CommentId> {
        let (session, _) = self.submitting_session(task)?;
        self.task_including_archived(task)?
            .item()
            .comments()
            .iter()
            .filter(|(_, comment)| {
                comment.kind == CommentKind::CommitMessage
                    && comment.session() == Some(session.id())
            })
            .max_by_key(|(id, comment)| (comment.at, **id))
            .map(|(id, _)| *id)
    }
}

/// `line` without `spans`, and without the brackets, spaces and separators that held only them.
fn without_spans(line: &str, spans: &[Range<usize>]) -> String {
    const SEPARATORS: [char; 3] = [',', ';', ':'];
    let indentation = line.len() - line.trim_start().len();
    let mut kept = String::with_capacity(line.len());
    let mut copied = 0;
    for span in spans {
        kept.push_str(&line[copied.min(span.start)..span.start]);
        let mut rest = &line[span.end..];
        loop {
            let (before, after) = (kept.trim_end(), rest.trim_start());
            let emptied = ["()", "[]", "{}", "``"]
                .iter()
                .any(|pair| before.ends_with(&pair[..1]) && after.starts_with(&pair[1..]));
            if !emptied {
                break;
            }
            let end = before.len() - 1;
            kept.truncate(end);
            rest = &after[1..];
        }
        if !kept.contains(char::is_alphanumeric) {
            // At most the marker of a list item is before it.
            rest = rest.trim_start_matches(|character: char| {
                character.is_whitespace() || SEPARATORS.contains(&character)
            });
        } else if rest.trim_start().starts_with([',', '.', ';', ':', ')']) || rest.trim().is_empty()
        {
            kept.truncate(kept.trim_end().len());
            rest = rest.trim_start();
        } else if kept.ends_with(' ') {
            rest = rest.trim_start();
        }
        copied = line.len() - rest.len();
    }
    let ends_with_removal = copied == line.len();
    kept.push_str(&line[copied..]);
    if ends_with_removal {
        kept.truncate(
            kept.trim_end_matches(|character: char| {
                character.is_whitespace() || SEPARATORS.contains(&character)
            })
            .len()
            .max(indentation.min(kept.len())),
        );
    }
    kept
}

/// Whether the last paragraph of `message`, not its subject, is made of trailers.
fn ends_with_trailers(message: &str) -> bool {
    let Some((_, last)) = message.rsplit_once("\n\n") else {
        return false;
    };
    last.lines().all(|line| {
        line.split_once(": ").is_some_and(|(key, value)| {
            !value.trim().is_empty()
                && !key.is_empty()
                && key
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
        })
    })
}
