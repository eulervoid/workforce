//! What the policy leaves out of the history: with `[commits] attribution = "principal"` the
//! agents, with `[merge] task_reference = "omitted"` the tasks. Commit messages that name them are
//! refused at submission, and what the daemon writes as it lands work, or opens a pull request for
//! it, leaves them out.

use std::ops::Range;

use crate::event::CommentKind;
use crate::id::{CommentId, HashId, TaskId};
use crate::identity::Actor;
use crate::item::Task;
use crate::policy::{AttributionConfig, LandingConfig, MergeMode, TaskReferenceConfig};
use crate::refs::{self, Token};
use crate::resolve::MentionTarget;
use crate::session::{CommitId, Verdict};
use crate::state::State;

/// What the policy says about how work shows in the history.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HistoryConfig {
    pub attribution: AttributionConfig,
    pub landing: LandingConfig,
    pub task_reference: TaskReferenceConfig,
    pub lands_through: LandsThrough,
}

/// What puts approved work onto its target, by the merge mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LandsThrough {
    /// The daemon, in merge mode `local`.
    #[default]
    Daemon,
    /// A pull request at the origin, in merge mode `origin`.
    PullRequest,
}

/// What the message is for that an agent gives as it submits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitMessage {
    /// Nothing would use one.
    Unused,
    /// The one commit the work is squashed into.
    SquashedCommit,
    /// The pull request, which has neither the title nor the body of a task it does not name.
    PullRequest,
}

impl HistoryConfig {
    /// What the message is for that an agent gives as it submits. That of a squashed commit is
    /// also the text of a pull request that does not name its task.
    pub fn submit_message(self) -> SubmitMessage {
        match (self.landing, self.lands_through, self.task_reference) {
            (LandingConfig::Squash, _, _) => SubmitMessage::SquashedCommit,
            (
                LandingConfig::Merge | LandingConfig::Commits,
                LandsThrough::PullRequest,
                TaskReferenceConfig::Omitted,
            ) => SubmitMessage::PullRequest,
            (LandingConfig::Merge | LandingConfig::Commits, LandsThrough::Daemon, _)
            | (
                LandingConfig::Merge | LandingConfig::Commits,
                LandsThrough::PullRequest,
                TaskReferenceConfig::Included,
            ) => SubmitMessage::Unused,
        }
    }
}

/// What a pull request says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullRequestText {
    pub title: String,
    pub body: String,
}

/// How much of the title goes into [`unnamed_branch`].
const MAX_SLUG_LEN: usize = 50;

/// The branch at the origin for the work of `task` when the history does not name tasks: the
/// words of the title the task was created with, and a few characters that keep it apart from
/// the branch of another task with that title. Made only of what never changes, so that every
/// device finds the pull request by it, whatever it knows and whenever it asks.
pub fn unnamed_branch(task: TaskId, created_title: &str) -> String {
    let mut words = String::with_capacity(created_title.len());
    let mut copied = 0;
    for (span, _) in refs::find(created_title) {
        words.push_str(&created_title[copied.min(span.start)..span.start]);
        words.push(' ');
        copied = span.end;
    }
    words.push_str(&created_title[copied..]);
    let mut name = String::new();
    for word in slug::slugify(words).split('-') {
        if word.is_empty() || word == "wf" {
            continue;
        }
        if name.len() + word.len() > MAX_SLUG_LEN {
            break;
        }
        name.push_str(word);
        name.push('-');
    }
    if name.is_empty() {
        name.push_str("change-");
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"wf/unnamed-branch/1");
    hasher.update(task.as_bytes());
    name.push_str(&hasher.finalize().to_hex()[..6]);
    name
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
                lands_through: match document.policy.merge.mode {
                    MergeMode::Local => LandsThrough::Daemon,
                    MergeMode::Origin { .. } => LandsThrough::PullRequest,
                },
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

    /// What the pull request of `task`, reviewed at `reviewed`, says; `branch` is the branch of
    /// the task. One that names the task has its title and body, and who approved it. One that
    /// does not has what the agent `written` for it, the first line as its title: the body of a
    /// task is written for agents. Work submitted before the policy left tasks out has no such
    /// text, and only the title of the task.
    pub fn pull_request_text(
        &self,
        task: &Task,
        reviewed: CommitId,
        branch: &str,
        written: Option<&str>,
    ) -> PullRequestText {
        let title = self.without_left_out(task.title(), branch);
        match self.history_config().task_reference {
            TaskReferenceConfig::Included => {
                let approval = self.approval_line(task, reviewed);
                let body = self.without_left_out(&task.body().render(), branch);
                PullRequestText {
                    title: format!("#{}: {title}", HashId::short(&task.id())),
                    body: match body.trim() {
                        "" => approval,
                        text => format!("{text}\n\n{approval}"),
                    },
                }
            }
            TaskReferenceConfig::Omitted => {
                let written = written
                    .map(|written| self.without_left_out(written, branch))
                    .unwrap_or_default();
                let (subject, body) = written.trim().split_once('\n').unwrap_or((&written, ""));
                let title = [subject.trim(), title.trim(), "Change"]
                    .into_iter()
                    .find(|title| !title.is_empty())
                    .unwrap_or_default();
                PullRequestText {
                    title: title.to_string(),
                    body: body.trim().to_string(),
                }
            }
        }
    }

    /// Names the `reviewed` commit of `task` and who approved it, without the agents when the
    /// history names none.
    fn approval_line(&self, task: &Task, reviewed: CommitId) -> String {
        let approvals: Vec<&Actor> = task
            .verdicts()
            .values()
            .filter(|review| review.commit == Some(reviewed) && review.verdict == Verdict::Approve)
            .map(|review| &review.by)
            .collect();
        if approvals.is_empty() {
            return format!("Reviewed commit {reviewed} needed no review in wf.");
        }
        let without_agents = self.history_config().attribution == AttributionConfig::Principal;
        let named: Vec<String> = approvals
            .into_iter()
            .filter(|by| match by {
                Actor::Agent { .. } => !without_agents,
                Actor::Principal(_) | Actor::Daemon(_) => true,
            })
            .map(|by| self.actor_label(by))
            .collect();
        if named.is_empty() {
            format!("Reviewed commit {reviewed}, approved in wf.")
        } else {
            format!(
                "Reviewed commit {reviewed}, approved in wf by {}.",
                named.join(", ")
            )
        }
    }

    /// The comment with the message of the latest submission of `task`, for what
    /// [`HistoryConfig::submit_message`] says.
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
