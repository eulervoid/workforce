//! `wf status`: whether the workforce is working, and what is next.

use std::collections::BTreeMap;
use std::fmt;

use jiff::Timestamp;
use serde::Serialize;
use wf_core::autonomy::StartMode;
use wf_core::brief::speaker;
use wf_core::claims::Presence;
use wf_core::commits::{AwaitedCommit, Fetching, Naming};
use wf_core::dispatch::UnmetRequirements;
use wf_core::graph::{DependencyGraph, Readiness};
use wf_core::id::{BundleId, HashId, TaskId};
use wf_core::identity::{Actor, AgentId, DeviceKey, PrincipalKey};
use wf_core::inbox::{InboxEntry, Waiting};
use wf_core::item::{BundleState, TaskEntry, TaskState};
use wf_core::name::{AgentName, ReviewStepName};
use wf_core::policy::{BranchName, UnknownKey};
use wf_core::resolve::MentionTarget;
use wf_core::session::{CommitId, HarnessFault};
use wf_core::shown::ShownState;
use wf_core::state::State;
use wf_daemon::caches::CacheUsage;
use wf_daemon::{MachineFaults, MergeProgress};
use wf_vcs::{TargetStanding, Upstream};

use super::{MergingView, PullRequestView, device_label, mention_label, timestamp_ms};

#[derive(Serialize)]
pub struct StatusView {
    pub name: String,
    pub id: String,
    pub members: Vec<String>,
    pub agents: usize,
    pub events: usize,
    pub pending: usize,
    pub heads: usize,
    pub archived_tasks: usize,
    pub forked_from: Option<String>,
    pub devices: Vec<DeviceStatus>,
    /// Whether this command was answered by the daemon of this machine, which starts the agents.
    pub daemon: bool,
    /// The holds that stand, the oldest first.
    pub holds: Vec<super::HoldView>,
    pub ready_tasks: usize,
    /// Live tasks whose submitted work waits for a verdict.
    pub review_tasks: usize,
    /// Live tasks whose submitted work is approved, or needs no review, and is not merged yet.
    pub merging_tasks: usize,
    /// The targets other than the policy's that unfinished tasks have.
    pub other_targets: Vec<OtherTargetView>,
    /// The sessions that work: a parked one is not among them.
    pub live_sessions: usize,
    /// Work sessions whose task waits on a dependency or an open blocker.
    pub parked_sessions: usize,
    /// Tasks whose sessions did not finish and whose recovery level leaves them to the principal.
    pub after_failures: Vec<String>,
    /// What waits on the principal, as `wf inbox` lists it, but for mentions, which hold nothing up.
    pub waiting_on_you: usize,
    pub flagged: Vec<Flag>,
    /// What to do next, if anything stands out.
    pub next: Option<String>,
    pub refolded: bool,
    /// What the caches in the agent repositories take, when the machine config sets a budget.
    pub caches: Option<CacheUsage>,
    /// What this device waits for before a session, a review or a merge can start, one line each.
    pub awaiting_commits: Vec<String>,
    /// In merge mode `origin`, the approved tasks whose pull request is open at the origin.
    pub at_origin: Vec<AtOriginView>,
    /// The approved tasks this device could not merge, and why.
    pub cannot_merge: Vec<CannotMergeView>,
    /// The targets of wf's repository that share no history with the tip the log names, one line
    /// each.
    pub unrelated_targets: Vec<String>,
    /// The targets of tasks that are not there, one line each.
    pub missing_targets: Vec<String>,
    /// How the target branches of the principal's checkout differ from wf's, those that do: the
    /// policy's first.
    pub checkout_targets: Vec<CheckoutTarget>,
}

/// A target other than the policy's, and how many tasks that are not finished go into it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OtherTargetView {
    pub target: BranchName,
    pub tasks: usize,
}

fn other_targets(state: &State) -> Vec<OtherTargetView> {
    let mut tasks: BTreeMap<BranchName, usize> = BTreeMap::new();
    for view in state.tasks() {
        let TaskEntry::Live(task) = view else {
            continue;
        };
        if task.state().is_terminal() {
            continue;
        }
        let other = state
            .target_of(task)
            .and_then(|target| super::not_the_policys(state, target));
        if let Some(target) = other {
            *tasks.entry(target).or_default() += 1;
        }
    }
    tasks
        .into_iter()
        .map(|(target, tasks)| OtherTargetView { target, tasks })
        .collect()
}

/// An approved task this device could not merge: it waits on the principal until it merges.
#[derive(Serialize)]
pub struct CannotMergeView {
    pub task: TaskId,
    pub title: String,
    pub what: String,
}

/// An approved task whose pull request is open at the origin, which merges it.
#[derive(Serialize)]
pub struct AtOriginView {
    pub task: TaskId,
    pub title: String,
    #[serde(flatten)]
    pub pull_request: PullRequestView,
}

/// Something wrong with the workforce that needs the principal. `wf status` prints it as one line,
/// and its JSON has that line; the dashboard shows its parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Flag {
    Stranded {
        item: TaskId,
        title: String,
    },
    /// A task that would be ready, but that no agent can take.
    Unstaffed {
        item: TaskId,
        title: String,
        unmet: UnmetRequirements,
    },
    /// A task that is not finished, in a bundle that is: nothing starts it.
    InFinishedBundle {
        item: TaskId,
        title: String,
        state: ShownState,
        bundle: BundleId,
        bundle_state: BundleState,
    },
    /// The review of the task waits for a step no agent that starts by itself can take.
    UnstaffedReview {
        item: TaskId,
        /// The named steps nobody can take.
        steps: Vec<ReviewStepName>,
    },
    AgentWithoutDevice {
        agent: FlaggedAgent,
    },
    UnreadablePolicy {
        error: String,
    },
    /// Keys of the policy in effect this version does not read: set by a newer wf, or before
    /// `wf policy apply` refused them.
    UnknownPolicyKeys {
        keys: Vec<UnknownKey>,
    },
    /// Events of the local log that an earlier version admitted and this one refuses.
    RefusedEvents {
        count: usize,
        /// One of them, by the start of its id, and why it is refused.
        example: String,
        reason: String,
    },
    /// A dependency of `from` on `to` that would close a cycle.
    IgnoredDependency {
        from: TaskId,
        to: TaskId,
    },
    /// A device wrote two different events with one sequence number.
    Equivocation {
        device: String,
        seq: u64,
    },
    InviteUsedTwice {
        device: DeviceKey,
        /// The device with its member.
        label: String,
    },
    Fork {
        by: String,
        to: String,
    },
    /// A fork that leaves out the principal of this device, who cannot follow it.
    ForkWithoutYou {
        by: String,
        to: String,
    },
    /// Merge mode `origin` opens pull requests with `gh`, which cannot on this machine, although
    /// it may make merges.
    GhUnusable {
        problem: GhProblem,
    },
    /// Agents run in a nono that is newer than any wf was tested with.
    UntestedNono {
        version: wf_nono::Version,
    },
    /// This machine was removed from the workforce.
    ThisMachineRemoved {
        by: String,
    },
}

/// Why `gh` on this machine cannot open pull requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GhProblem {
    Missing,
    NotLoggedIn,
    /// Anything else, as `gh` or running it said.
    Failed {
        error: String,
    },
}

/// The commands that get a task staffed: an agent or this machine offers more, or the task requires
/// less. What an agent or a machine offers is replaced as a whole, so none of them is filled in.
fn staffing_commands(task: TaskId) -> Vec<String> {
    vec![
        "wf agent edit <name>".to_string(),
        "wf device edit --hardware …".to_string(),
        format!("wf task edit {}", task.short()),
    ]
}

/// What to do about requirements nobody meets, with [`staffing_commands`].
pub fn staffing_advice(task: TaskId) -> String {
    format!(
        "change what is offered or required with {}",
        in_backticks(&staffing_commands(task))
    )
}

fn in_backticks(commands: &[String]) -> String {
    commands
        .iter()
        .map(|command| format!("`{command}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a flag or a task says the review waits for: the named steps, or just an agent step.
pub fn unstaffed_steps(steps: &[ReviewStepName]) -> String {
    match steps {
        [] => "an agent step".to_string(),
        [only] => format!("the agent step `{only}`"),
        several => format!(
            "the agent steps {}",
            several
                .iter()
                .map(|step| format!("`{step}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The agent a flag is about. Only its own principal can edit or host it, so the flag of another
/// member's agent names no command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlaggedAgent {
    Own(AgentName),
    /// Called `label`, such as `@bob/coder`.
    OfOtherMember {
        label: String,
    },
}

impl FlaggedAgent {
    fn new(state: &State, agent: &AgentId, own: Option<DeviceKey>) -> Self {
        if own.and_then(|own| state.principal_of(&own)) == Some(agent.principal) {
            FlaggedAgent::Own(agent.name.clone())
        } else {
            FlaggedAgent::OfOtherMember {
                label: mention_label(state, &MentionTarget::Agent(agent.clone())),
            }
        }
    }

    /// The agent as an argument of a command of this principal.
    fn own(&self) -> Option<&AgentName> {
        match self {
            FlaggedAgent::Own(name) => Some(name),
            FlaggedAgent::OfOtherMember { .. } => None,
        }
    }
}

impl fmt::Display for FlaggedAgent {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            FlaggedAgent::Own(name) => write!(formatter, "{name}"),
            FlaggedAgent::OfOtherMember { label } => write!(formatter, "{label}"),
        }
    }
}

impl Flag {
    /// What kind of trouble it is, in a few words.
    pub fn heading(&self) -> &'static str {
        match self {
            Flag::Stranded { .. } => "stranded",
            Flag::Unstaffed { .. } => "unstaffed",
            Flag::InFinishedBundle { .. } => "in a finished bundle",
            Flag::UnstaffedReview { .. } => "review no agent can take",
            Flag::AgentWithoutDevice { .. } => "agent no device hosts",
            Flag::UnreadablePolicy { .. } => "unreadable policy",
            Flag::UnknownPolicyKeys { .. } => "policy keys wf does not read",
            Flag::RefusedEvents { .. } => "events wf refuses",
            Flag::IgnoredDependency { .. } => "dependency cycle",
            Flag::Equivocation { .. } => "equivocation",
            Flag::InviteUsedTwice { .. } => "invite used twice",
            Flag::Fork { .. } => "fork announced",
            Flag::ForkWithoutYou { .. } => "fork without you",
            Flag::GhUnusable { .. } => "no usable gh",
            Flag::UntestedNono { .. } => "untested nono",
            Flag::ThisMachineRemoved { .. } => "machine removed",
        }
    }

    /// What is wrong, without the command that fixes it.
    pub fn what(&self) -> String {
        match self {
            Flag::Stranded { item, title } => format!(
                "#{} \"{title}\" is stranded: a dependency was cancelled",
                item.short()
            ),
            Flag::Unstaffed { item, title, unmet } => {
                format!("#{} \"{title}\" is unstaffed: {unmet}", item.short())
            }
            Flag::InFinishedBundle {
                item,
                title,
                state,
                bundle,
                bundle_state,
            } => format!(
                "#{} \"{title}\" is {state}, but its bundle #{} is {bundle_state}, so nothing starts it",
                item.short(),
                bundle.short()
            ),
            Flag::UnstaffedReview { item, steps } => format!(
                "the review of #{} waits for {} that no agent started on this workforce can take",
                item.short(),
                unstaffed_steps(steps)
            ),
            Flag::AgentWithoutDevice { agent } => {
                format!("agent {agent} starts automatically but no device hosts it")
            }
            Flag::UnreadablePolicy { error } => format!(
                "this version of wf cannot read the policy set last ({error}), so it runs on the last one it could read; update wf, or replace the policy"
            ),
            Flag::UnknownPolicyKeys { keys } => format!(
                "this version of wf does not read {} {} of the policy",
                if keys.len() == 1 {
                    "the key"
                } else {
                    "the keys"
                },
                keys.iter()
                    .map(|key| format!("`{}`", key.path()))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Flag::RefusedEvents {
                count,
                example,
                reason,
            } => format!(
                "this version of wf refuses {} of the log that an earlier one took in, and leaves out what {}: {example} ({reason}); devices on another version may show more",
                if *count == 1 {
                    "an event".to_string()
                } else {
                    format!("{count} events")
                },
                if *count == 1 {
                    "it says"
                } else {
                    "they say, such as"
                },
            ),
            Flag::IgnoredDependency { from, to } => format!(
                "dependency #{} -> #{} ignored: concurrent links formed a cycle",
                from.short(),
                to.short()
            ),
            Flag::Equivocation { device, seq } => format!(
                "device {device} wrote two different events with seq {seq}; it was cloned or restored from a snapshot"
            ),
            Flag::InviteUsedTwice { label, .. } => {
                format!("device {label} was bound with an invite that two devices used")
            }
            Flag::Fork { by, to } => format!("{by} forked this workforce to {to}"),
            Flag::ForkWithoutYou { by, to } => format!(
                "{by} forked this workforce to {to} and left you out, so you cannot follow it; \
                 this workforce stays as it is"
            ),
            Flag::GhUnusable { problem } => {
                let why = match problem {
                    GhProblem::Missing => "which this machine does not have".to_string(),
                    GhProblem::NotLoggedIn => {
                        "which is not logged in to GitHub on this machine".to_string()
                    }
                    GhProblem::Failed { error } => format!("which fails on this machine: {error}"),
                };
                format!("merge mode `origin` opens pull requests with `gh`, {why}")
            }
            Flag::UntestedNono { version } => wf_nono::untested_note(version),
            Flag::ThisMachineRemoved { by } => format!(
                "{by} removed this machine from the workforce: it starts no agents, no device answers it, and nothing written here counts"
            ),
        }
    }

    /// The commands that fix it, any one of them; none where no command does.
    pub fn commands(&self) -> Vec<String> {
        match self {
            Flag::Unstaffed { item, .. } => staffing_commands(*item),
            Flag::AgentWithoutDevice { agent } => agent
                .own()
                .map(|name| format!("wf device edit --agent {name}=1"))
                .into_iter()
                .collect(),
            Flag::UnreadablePolicy { .. } | Flag::UnknownPolicyKeys { .. } => {
                vec!["wf policy edit".to_string()]
            }
            Flag::InviteUsedTwice { device, .. } => {
                vec![format!("wf device remove {}", device.fmt_short())]
            }
            Flag::Fork { to, .. } => vec![format!("wf fork accept {to}")],
            Flag::InFinishedBundle { item, .. } => {
                vec![format!("wf task edit {} --no-bundle", item.short())]
            }
            Flag::GhUnusable {
                problem: GhProblem::NotLoggedIn,
            } => vec!["gh auth login".to_string()],
            Flag::GhUnusable {
                problem: GhProblem::Missing | GhProblem::Failed { .. },
            }
            | Flag::Stranded { .. }
            | Flag::UnstaffedReview { .. }
            | Flag::RefusedEvents { .. }
            | Flag::IgnoredDependency { .. }
            | Flag::ForkWithoutYou { .. }
            | Flag::UntestedNono { .. }
            | Flag::ThisMachineRemoved { .. }
            | Flag::Equivocation { .. } => Vec::new(),
        }
    }

    /// The task it is about, where it is about one.
    pub fn item(&self) -> Option<TaskId> {
        match self {
            Flag::Stranded { item, .. }
            | Flag::Unstaffed { item, .. }
            | Flag::InFinishedBundle { item, .. }
            | Flag::UnstaffedReview { item, .. }
            | Flag::IgnoredDependency { from: item, .. } => Some(*item),
            Flag::AgentWithoutDevice { .. }
            | Flag::UnreadablePolicy { .. }
            | Flag::UnknownPolicyKeys { .. }
            | Flag::RefusedEvents { .. }
            | Flag::Equivocation { .. }
            | Flag::InviteUsedTwice { .. }
            | Flag::Fork { .. }
            | Flag::ForkWithoutYou { .. }
            | Flag::GhUnusable { .. }
            | Flag::UntestedNono { .. }
            | Flag::ThisMachineRemoved { .. } => None,
        }
    }
}

/// The line `wf status` prints: what is wrong, then how the commands fix it.
impl fmt::Display for Flag {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let what = self.what();
        let commands = self.commands();
        if commands.is_empty() {
            return write!(formatter, "{what}");
        }
        let commands = in_backticks(&commands);
        match self {
            Flag::UnreadablePolicy { .. } => write!(formatter, "{what} with {commands}"),
            Flag::UnknownPolicyKeys { .. } => write!(
                formatter,
                "{what}; update wf if a newer one set the policy, or remove what it does not read with {commands}"
            ),
            Flag::Unstaffed { item, .. } => {
                write!(formatter, "{what}; {}", staffing_advice(*item))
            }
            Flag::InviteUsedTwice { .. } => write!(formatter, "{what}; {commands} removes it"),
            Flag::Fork { .. } => write!(formatter, "{what}; {commands} follows it"),
            Flag::InFinishedBundle { .. } => {
                write!(formatter, "{what}; finish or cancel it, or {commands}")
            }
            Flag::AgentWithoutDevice { .. }
            | Flag::Stranded { .. }
            | Flag::UnstaffedReview { .. }
            | Flag::RefusedEvents { .. }
            | Flag::IgnoredDependency { .. }
            | Flag::ForkWithoutYou { .. }
            | Flag::ThisMachineRemoved { .. }
            | Flag::Equivocation { .. }
            | Flag::UntestedNono { .. }
            | Flag::GhUnusable { .. } => write!(formatter, "{what}; {commands}"),
        }
    }
}

impl Serialize for Flag {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// How a target branch of the principal's checkout differs from the same one in wf's repository,
/// which agents start from. `wf status` prints it as one line, and its JSON has that line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutTarget {
    branch: String,
    named_by: TargetNamedBy,
    standing: CheckoutStanding,
    /// Where the checkout's commits on the target go: to `wf`, or in merge mode `origin` to the
    /// origin, which wf's repository follows.
    upstream: Upstream,
}

/// What makes a branch a target, which decides the command that brings it up to date: wf sets the
/// upstream of the policy's target, so a plain `git pull` does on it. The upstream of any other
/// target is not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetNamedBy {
    Policy,
    /// Tasks and bundles.
    Items,
}

/// [`TargetStanding`] without `Same`, which says nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckoutStanding {
    OnlyInCheckout,
    Ahead {
        commits: usize,
    },
    Behind {
        commits: usize,
    },
    /// `replaced` as in [`TargetStanding::Diverged`].
    Diverged {
        replaced: Option<CommitId>,
    },
}

impl CheckoutTarget {
    /// What there is to say about `branch` standing as `standing`, for a checkout whose commits
    /// go to `upstream`; nothing when it is the same.
    pub fn new(
        branch: &str,
        named_by: TargetNamedBy,
        standing: TargetStanding,
        upstream: Upstream,
    ) -> Option<Self> {
        let standing = match standing {
            TargetStanding::Same => return None,
            TargetStanding::OnlyInCheckout => CheckoutStanding::OnlyInCheckout,
            TargetStanding::Ahead { commits } => CheckoutStanding::Ahead { commits },
            TargetStanding::Behind { commits } => CheckoutStanding::Behind { commits },
            TargetStanding::Diverged { replaced } => CheckoutStanding::Diverged { replaced },
        };
        Some(Self {
            branch: branch.to_string(),
            named_by,
            standing,
            upstream,
        })
    }

    /// Whether agents miss commits of the checkout, which every command warns of. Being behind
    /// is normal after merges, and only `wf status` and the dashboard say so.
    pub fn warns(&self) -> bool {
        match self.standing {
            CheckoutStanding::OnlyInCheckout
            | CheckoutStanding::Ahead { .. }
            | CheckoutStanding::Diverged { .. } => true,
            CheckoutStanding::Behind { .. } => false,
        }
    }

    /// What is wrong in a few words, as the header of the dashboard has it: `main 2 ahead of wf`.
    pub fn brief(&self) -> String {
        let (branch, remote) = (&self.branch, wf_vcs::REMOTE);
        match self.standing {
            CheckoutStanding::OnlyInCheckout => format!("{branch} not in {remote}"),
            CheckoutStanding::Ahead { commits } => format!("{branch} {commits} ahead of {remote}"),
            CheckoutStanding::Behind { commits } => {
                format!("{branch} {commits} behind {remote}")
            }
            CheckoutStanding::Diverged { .. } => format!("{branch} diverged from {remote}"),
        }
    }

    /// What is wrong, without the command that fixes it.
    pub fn what(&self) -> String {
        let branch = &self.branch;
        let commits = |count: usize| match count {
            1 => "1 commit".to_string(),
            count => format!("{count} commits"),
        };
        match self.standing {
            CheckoutStanding::OnlyInCheckout => match self.upstream {
                Upstream::Wf => format!(
                    "{branch} is only here and not in wf's repository, which agents start from"
                ),
                Upstream::Origin => format!(
                    "{branch} is only here and not in wf's repository, which agents start from \
                     and which follows the origin"
                ),
            },
            CheckoutStanding::Ahead { commits: count } => match self.upstream {
                Upstream::Wf => format!(
                    "{branch} here has {} that wf's repository lacks, and agents start from wf's",
                    commits(count)
                ),
                Upstream::Origin => format!(
                    "{branch} here has {} that wf's repository lacks, and agents start from wf's, \
                     which follows the origin",
                    commits(count)
                ),
            },
            CheckoutStanding::Behind { commits: count } => {
                format!("{branch} here is {} behind wf's repository", commits(count))
            }
            CheckoutStanding::Diverged { replaced: Some(_) } => format!(
                "{branch} in wf's repository was rewritten, and {branch} here still has what that replaced, so a push is refused until it is rebased onto {}/{branch}",
                self.upstream.remote()
            ),
            CheckoutStanding::Diverged { replaced: None } => format!(
                "{branch} here and in wf's repository have diverged, so a push is refused until it is rebased onto {}/{branch}",
                self.upstream.remote()
            ),
        }
    }

    /// The command that fixes it. A pull or a rebase works on the branch that is checked out, which may be
    /// another one by the time the command is run, so it always switches to the target first.
    pub fn command(&self) -> String {
        let (remote, branch) = (self.upstream.remote(), &self.branch);
        match (self.standing, self.named_by) {
            (CheckoutStanding::OnlyInCheckout | CheckoutStanding::Ahead { .. }, _) => {
                format!("git push {remote} {branch}")
            }
            (CheckoutStanding::Behind { .. }, TargetNamedBy::Policy) => {
                format!("git switch {branch} && git pull")
            }
            (CheckoutStanding::Behind { .. }, TargetNamedBy::Items) => {
                format!("git switch {branch} && git pull --ff-only {remote} {branch}")
            }
            (CheckoutStanding::Diverged { replaced }, _) => {
                self.upstream.rebase_command(branch, replaced)
            }
        }
    }
}

/// The line `wf status` prints: what is wrong, then the command that fixes it.
impl fmt::Display for CheckoutTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{}: `{}`", self.what(), self.command())
    }
}

impl Serialize for CheckoutTarget {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

/// What came of bringing a target of the principal's checkout and wf's in step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetFollowed {
    /// One fast-forwarded the other, and they are at the same commit now.
    Moved(CheckoutMove),
    /// They still stand apart, as this says.
    Apart(CheckoutTarget),
}

/// What wf moved to bring a target of the principal's checkout and wf's in step, said in one
/// line: `main: pushed 2 commits to wf`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutMove {
    branch: String,
    direction: MoveDirection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveDirection {
    /// The branch went to wf's repository, which had none of its name.
    Created,
    /// The checkout's commits went to wf's repository.
    Pushed { commits: usize },
    /// The checkout took the commits merged in wf's repository.
    FastForwarded { commits: usize },
}

impl CheckoutMove {
    /// The checkout's `branch`, which wf's repository lacked, was pushed to it.
    pub fn created(branch: &str) -> Self {
        Self {
            branch: branch.to_string(),
            direction: MoveDirection::Created,
        }
    }

    /// `commits` of the checkout's `branch` were pushed to wf's repository.
    pub fn pushed(branch: &str, commits: usize) -> Self {
        Self {
            branch: branch.to_string(),
            direction: MoveDirection::Pushed { commits },
        }
    }

    /// The checkout's `branch` was fast-forwarded by `commits` of wf's repository.
    pub fn fast_forwarded(branch: &str, commits: usize) -> Self {
        Self {
            branch: branch.to_string(),
            direction: MoveDirection::FastForwarded { commits },
        }
    }
}

impl fmt::Display for CheckoutMove {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let (branch, remote) = (&self.branch, wf_vcs::REMOTE);
        let plural = |count: usize| if count == 1 { "" } else { "s" };
        match self.direction {
            MoveDirection::Created => {
                write!(formatter, "{branch}: pushed to {remote}, as a new branch")
            }
            MoveDirection::Pushed { commits } => write!(
                formatter,
                "{branch}: pushed {commits} commit{} to {remote}",
                plural(commits)
            ),
            MoveDirection::FastForwarded { commits } => write!(
                formatter,
                "{branch}: fast-forwarded {commits} merged commit{} from {remote}",
                plural(commits)
            ),
        }
    }
}

/// What `wf status` knows besides the state.
pub struct StatusContext<'a> {
    /// How the target branches of the principal's checkout differ from wf's, those that do.
    pub checkout_targets: Vec<CheckoutTarget>,
    /// [`State::inbox`].
    pub inbox: &'a [InboxEntry],
    pub own: Option<DeviceKey>,
    /// What the daemon knows of which devices are there; `None` without a daemon.
    pub presence: Option<&'a Presence>,
    pub now_ms: u64,
    pub daemon: bool,
    pub waiting_on_you: usize,
    pub refolded: bool,
    pub caches: Option<CacheUsage>,
    /// What is wrong with the machine, as far as the daemon says.
    pub machine_faults: &'a MachineFaults,
    /// Where approved work is on its way to the target, as the daemon says.
    pub merges: &'a [MergeProgress],
    /// The commits the log names that this device has not got yet.
    pub awaited: &'a [AwaitedCommit],
    /// Who removed this machine from the workforce, once it knows of it.
    pub removed_by: Option<PrincipalKey>,
    /// What keeps `gh` from opening pull requests on this machine, where merge mode `origin` needs
    /// it here. Only `wf status` asks `gh`.
    pub gh: Option<GhProblem>,
    /// The version of the nono agents run in, when wf was not tested with it. Only `wf status` asks
    /// nono.
    pub untested_nono: Option<wf_nono::Version>,
}

/// What the commits wait for, as `wf status` and the dashboard say it: the task, the commit, what
/// the log names it for and the device it is to come from, or since when no device had it.
pub fn awaiting_lines(state: &State, awaited: &[AwaitedCommit]) -> Vec<String> {
    awaited
        .iter()
        .map(|AwaitedCommit { named, fetching }| {
            let (waiting, what) = match named.naming {
                Naming::Head { item, session } => {
                    let what = match state.session(session) {
                        Some(session) => {
                            format!("the work of {}", speaker(state, &session.actor()))
                        }
                        None => "the work of a session".to_string(),
                    };
                    (item_label(state, item), what)
                }
                Naming::Submitted { item } => (
                    item_label(state, item),
                    "the commit under review".to_string(),
                ),
                Naming::Target => ("the target".to_string(), "its tip".to_string()),
            };
            let (commit, device) = (named.commit.short(), device_label(state, named.author));
            match fetching {
                Fetching::Underway => {
                    format!("{waiting}: waiting for commit {commit} ({what}) from {device}")
                }
                Fetching::Unavailable { since_ms } => format!(
                    "{waiting}: commit {commit} ({what}) is unavailable: {device} named \
                     it, and no device has had it since {}",
                    super::timestamp_ms(*since_ms)
                ),
            }
        })
        .collect()
}

/// `#abc123 "Title"`, as a line of what waits for commits names the task.
fn item_label(state: &State, item: TaskId) -> String {
    let title = match state.task(item) {
        Some(TaskEntry::Live(live)) => live.title().to_string(),
        Some(TaskEntry::Archived(_)) | None => "(archived)".to_string(),
    };
    format!("#{} \"{title}\"", item.short())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeviceStatus {
    pub name: String,
    #[serde(flatten)]
    pub presence: DevicePresence,
}

/// Whether a device is there, as far as this machine knows. Written as `presence` with its name,
/// and `last_seen` beside it where there is one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "presence", rename_all = "snake_case")]
pub enum DevicePresence {
    /// The device that asks.
    ThisDevice,
    /// No daemon runs here, and only a running daemon hears from devices.
    Unknown,
    /// Heard from within the lease, or the daemon has not run for a lease yet. `last_seen` is
    /// `None` while it was not heard from since the daemon started.
    There { last_seen: Option<Timestamp> },
    /// Silent for longer than the lease: another device of its principal takes over what its
    /// sessions claim.
    Gone { last_seen: Option<Timestamp> },
    /// It was removed from the workforce, and no device answers it.
    Removed {
        #[serde(flatten)]
        removal: RemovalView,
        at: Timestamp,
    },
}

/// Who removed a device, and how much of what it wrote does not count, as it was not here when it
/// was removed: `removed by @ada, 3 of its events are void`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemovalView {
    pub removed_by: String,
    pub void_events: usize,
}

impl fmt::Display for RemovalView {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "removed by {}", self.removed_by)?;
        match self.void_events {
            0 => Ok(()),
            1 => formatter.write_str(", 1 of its events is void"),
            several => write!(formatter, ", {several} of its events are void"),
        }
    }
}

impl DevicePresence {
    /// Of `device` at `now_ms`, read from what the daemon knows, `presence`, against the lease of
    /// the policy.
    pub fn of(
        state: &State,
        device: DeviceKey,
        own: Option<DeviceKey>,
        presence: Option<&Presence>,
        now_ms: u64,
    ) -> Self {
        if let Some(removal) = state.removal_of(device) {
            return DevicePresence::Removed {
                removal: RemovalView {
                    removed_by: state.actor_label(&Actor::Principal(removal.by())),
                    void_events: state
                        .void_events()
                        .find(|(author, _)| *author == device)
                        .map_or(0, |(_, events)| events.len()),
                },
                at: timestamp_ms(removal.stamp.hlc.wall_ms()),
            };
        }
        if Some(device) == own {
            return DevicePresence::ThisDevice;
        }
        let Some(presence) = presence else {
            return DevicePresence::Unknown;
        };
        let last_seen = presence
            .heard_ms()
            .find(|(heard, _)| *heard == device)
            .map(|(_, at)| timestamp_ms(at));
        if presence.gone(device, state.lease(), now_ms) {
            DevicePresence::Gone { last_seen }
        } else {
            DevicePresence::There { last_seen }
        }
    }
}

/// Whether a device other than this one has an agent that starts on its own and could take a ready
/// task.
#[derive(Debug, PartialEq, Eq)]
enum StartsElsewhere {
    No,
    /// On a device that is not known to be gone.
    There,
    /// Only on devices that are gone.
    OnlyGone(AgentOnGoneDevices),
}

/// An agent that could take a ready task if one of its devices were there.
#[derive(Debug, PartialEq, Eq)]
struct AgentOnGoneDevices {
    agent: FlaggedAgent,
    /// The names of the devices that run it, at least one.
    devices: Vec<String>,
    /// The command that has this device run the agent too; `None` where this device could not take
    /// the task with it, or the agent is another member's.
    run_here: Option<String>,
}

impl StartsElsewhere {
    fn of(state: &State, own: Option<DeviceKey>, presence: Option<&Presence>, now_ms: u64) -> Self {
        let mut gone: BTreeMap<AgentId, Vec<String>> = BTreeMap::new();
        for info in state.devices().filter(|info| Some(info.device) != own) {
            for (agent, _) in state.auto_agents(info.device) {
                if state
                    .dispatchable(info.device, &agent, &Default::default())
                    .is_empty()
                {
                    continue;
                }
                match DevicePresence::of(state, info.device, own, presence, now_ms) {
                    DevicePresence::Gone { .. } => gone
                        .entry(agent)
                        .or_default()
                        .push(state.device_name(info.device)),
                    DevicePresence::Removed { .. } => {}
                    DevicePresence::ThisDevice
                    | DevicePresence::Unknown
                    | DevicePresence::There { .. } => return StartsElsewhere::There,
                }
            }
        }
        // Rather an agent that this device could run than one it could not.
        gone.into_iter()
            .map(|(agent, devices)| AgentOnGoneDevices {
                run_here: own.and_then(|device| run_here_command(state, device, &agent)),
                agent: FlaggedAgent::new(state, &agent, own),
                devices,
            })
            .min_by_key(|agent| agent.run_here.is_none())
            .map_or(StartsElsewhere::No, StartsElsewhere::OnlyGone)
    }
}

/// The command that adds `agent` to those `device` runs, if it could take a ready task there.
/// `wf device edit --agent` replaces the list, so the command names the agents already on it too.
fn run_here_command(state: &State, device: DeviceKey, agent: &AgentId) -> Option<String> {
    if state.principal_of(&device) != Some(agent.principal)
        || state
            .dispatchable(device, agent, &Default::default())
            .is_empty()
    {
        return None;
    }
    let mut agents = state
        .device_profile(device)
        .map(|profile| profile.agents.clone())
        .unwrap_or_default();
    agents.insert(agent.name.clone(), 1);
    let flags: String = agents
        .iter()
        .map(|(name, sessions)| format!(" --agent {name}={sessions}"))
        .collect();
    Some(format!("wf device edit{flags}"))
}

/// ``coder runs only on vm, which is gone; to run it here too: `wf device edit --agent coder=1` ``
impl fmt::Display for AgentOnGoneDevices {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let are_gone = match self.devices.len() {
            1 => "which is gone",
            _ => "which are gone",
        };
        write!(
            formatter,
            "{} runs only on {}, {are_gone}",
            self.agent,
            self.devices.join(", ")
        )?;
        match &self.run_here {
            Some(command) => write!(formatter, "; to run it here too: `{command}`"),
            None => Ok(()),
        }
    }
}

pub fn status(state: &State, graph: &DependencyGraph, context: StatusContext) -> StatusView {
    let StatusContext {
        own,
        presence,
        now_ms,
        daemon,
        waiting_on_you,
        refolded,
        caches,
        machine_faults,
        merges,
        awaited,
        checkout_targets,
        inbox,
        removed_by,
        gh,
        untested_nono,
    } = context;
    let (mut review_tasks, mut merging_tasks) = (0, 0);
    let mut flagged = Vec::new();
    let mut archived_tasks = 0;
    for view in state.tasks() {
        match view {
            TaskEntry::Archived(_) => archived_tasks += 1,
            TaskEntry::Live(item) => {
                let shown = state
                    .shown_state(item.id())
                    .expect("the task is one of the state");
                match shown {
                    ShownState::Review => review_tasks += 1,
                    ShownState::Merging => merging_tasks += 1,
                    ShownState::Draft
                    | ShownState::Open
                    | ShownState::Active
                    | ShownState::Done
                    | ShownState::Cancelled => {}
                }
                match state.readiness(graph, item) {
                    Some(Readiness::Stranded) => flagged.push(Flag::Stranded {
                        item: item.id(),
                        title: item.title().to_string(),
                    }),
                    Some(Readiness::Unstaffed) => flagged.push(Flag::Unstaffed {
                        item: item.id(),
                        title: item.title().to_string(),
                        unmet: state
                            .unmet_requirements(item)
                            .expect("an unstaffed task has requirements nobody meets"),
                    }),
                    Some(
                        Readiness::Ready
                        | Readiness::Claimed
                        | Readiness::Blocked
                        | Readiness::Held(_),
                    )
                    | None => {}
                }
                if let Some(bundle) = state.bundle_of(item)
                    && bundle.state().is_terminal()
                    && !item.state().is_terminal()
                {
                    flagged.push(Flag::InFinishedBundle {
                        item: item.id(),
                        title: item.title().to_string(),
                        state: shown,
                        bundle: bundle.id(),
                        bundle_state: bundle.state(),
                    });
                }
            }
        }
    }
    for (item, steps) in state.unstaffed_reviews() {
        flagged.push(Flag::UnstaffedReview { item, steps });
    }
    for (id, definition) in state.agents() {
        if definition.autonomy.start != StartMode::Auto {
            continue;
        }
        let hosted = state.devices().any(|device| {
            device.principal == id.principal
                && device.removed.is_none()
                && device
                    .profile
                    .is_some_and(|profile| profile.agents.contains_key(&id.name))
        });
        if !hosted {
            flagged.push(Flag::AgentWithoutDevice {
                agent: FlaggedAgent::new(state, id, own),
            });
        }
    }
    if let Some(error) = state.unreadable_policy() {
        flagged.push(Flag::UnreadablePolicy {
            error: wf_daemon::explain(&error),
        });
    }
    let keys = state.unknown_policy_keys();
    if !keys.is_empty() {
        flagged.push(Flag::UnknownPolicyKeys { keys });
    }
    if let Some((id, reason)) = state.refused_events().next() {
        flagged.push(Flag::RefusedEvents {
            count: state.refused_events().count(),
            example: id.short(),
            reason: reason.to_string(),
        });
    }
    for edge in graph.ignored() {
        flagged.push(Flag::IgnoredDependency {
            from: edge.from,
            to: edge.to,
        });
    }
    for (device, seq) in state.equivocations() {
        flagged.push(Flag::Equivocation {
            device: device.fmt_short(),
            seq,
        });
    }
    for info in state
        .devices()
        .filter(|info| info.invite_redeemed_twice && info.removed.is_none())
    {
        flagged.push(Flag::InviteUsedTwice {
            device: info.device,
            label: device_label(state, info.device),
        });
    }
    let mut devices: Vec<DeviceStatus> = state
        .devices()
        .map(|info| DeviceStatus {
            name: state.device_name(info.device),
            presence: DevicePresence::of(state, info.device, own, presence, now_ms),
        })
        .collect();
    // The removed ones last.
    devices.sort_by_key(|device| matches!(device.presence, DevicePresence::Removed { .. }));
    for announcement in state.announcements() {
        let by = state.actor_label(&Actor::Principal(announcement.by));
        let to = announcement.to.to_string();
        let left_out = own
            .and_then(|device| state.principal_of(&device))
            .is_some_and(|principal| !announcement.members.contains(&principal));
        flagged.push(if left_out {
            Flag::ForkWithoutYou { by, to }
        } else {
            Flag::Fork { by, to }
        });
    }
    if let Some(by) = removed_by {
        flagged.push(Flag::ThisMachineRemoved {
            by: state.actor_label(&Actor::Principal(by)),
        });
    }
    if let Some(problem) = gh {
        flagged.push(Flag::GhUnusable { problem });
    }
    if let Some(version) = untested_nono {
        flagged.push(Flag::UntestedNono { version });
    }
    // In the order of their text, as `wf status` lists them.
    flagged.sort_by_cached_key(ToString::to_string);
    flagged.dedup();
    let sessions = super::session_counts(state, graph);
    let after_failures: Vec<String> = inbox
        .iter()
        .filter_map(|entry| match entry.waiting {
            Waiting::Recovery {
                ref role,
                failures,
                last,
            } => {
                let task = state.task_id(entry.item)?;
                Some(format!(
                    "#{} \"{}\": {}",
                    entry.item.short(),
                    state.inbox_title(entry.item),
                    state.recovery_waits(task, role, failures, last)
                ))
            }
            Waiting::Blocker { .. }
            | Waiting::PrincipalReview { .. }
            | Waiting::Mention { .. }
            | Waiting::Draft => None,
        })
        .collect();
    let ready_tasks = state.ready_tasks().len();
    let auto_agents = state
        .agents()
        .any(|(_, definition)| definition.autonomy.start == StartMode::Auto);
    let harness_unknown = |harness: &wf_core::name::HarnessName| {
        machine_faults
            .harnesses
            .get(harness)
            .is_some_and(|at_fault| at_fault.fault == HarnessFault::Unknown)
    };
    // Whether an auto agent of this device with an unknown harness (or with a known one) has
    // something to take.
    let takes_here = |device, unknown: bool| {
        state.auto_agents(device).iter().any(|(agent, definition)| {
            harness_unknown(&definition.harness) == unknown
                && !state
                    .dispatchable(device, agent, &Default::default())
                    .is_empty()
        })
    };
    let an_agent_starts_here = own.is_some_and(|device| takes_here(device, false));
    let elsewhere = StartsElsewhere::of(state, own, presence, now_ms);
    let unknown_harness_stops_some = own.is_some_and(|device| takes_here(device, true));
    let warned = checkout_targets.iter().find(|target| target.warns());
    let next = if removed_by.is_some() {
        None
    } else if let Some(target) = warned {
        Some(target.to_string())
    } else if let Some(hold) = own.and_then(|device| state.holds_on(device).next()) {
        Some(format!(
            "work here is held: `{}` lets it go on",
            super::hold_view(state, hold).resume_command()
        ))
    } else if state.agents().next().is_none() {
        Some("add an agent: `wf agent add`".to_string())
    } else if !daemon && auto_agents {
        Some("start the daemon, which starts the agents: `wf daemon start`".to_string())
    } else if waiting_on_you > 0 {
        Some(format!("{waiting_on_you} waiting on you: `wf inbox`"))
    } else if sessions.live + sessions.parked > 0 {
        Some("follow the agents: `wf`".to_string())
    } else if ready_tasks == 0 {
        let has_draft = state
            .live_tasks()
            .any(|task| task.state() == TaskState::Draft);
        Some(if has_draft {
            "release a draft: `wf task open`, or add a task: `wf task add`".to_string()
        } else {
            "add a task: `wf task add`".to_string()
        })
    } else if !an_agent_starts_here && elsewhere != StartsElsewhere::There {
        let tasks = if ready_tasks == 1 { "task" } else { "tasks" };
        if unknown_harness_stops_some {
            Some(format!(
                "{ready_tasks} ready {tasks}, but the harness of every agent that could take them is unknown: `wf agent edit <name> --harness …`"
            ))
        } else if let StartsElsewhere::OnlyGone(gone) = elsewhere {
            Some(format!("{ready_tasks} ready {tasks}, but {gone}"))
        } else {
            Some(format!(
                "{ready_tasks} ready {tasks}, but no agent starts on its own: `wf agent edit <name> --start auto`"
            ))
        }
    } else if unknown_harness_stops_some {
        Some(
            "some agents that could take ready tasks have an unknown harness: `wf agent edit <name> --harness …`"
                .to_string(),
        )
    } else {
        checkout_targets.first().map(ToString::to_string)
    };
    StatusView {
        name: state.name().unwrap_or_default().to_string(),
        id: state
            .workforce_id()
            .map(|id| id.to_string())
            .unwrap_or_default(),
        members: state
            .members()
            .map(|(_, member)| format!("@{} ({})", member.handle, member.role.name()))
            .collect(),
        agents: state.agents().count(),
        events: state.event_count(),
        pending: state.pending_events().count(),
        heads: state.heads().len(),
        archived_tasks,
        forked_from: state.fork_point().map(|(parent, _)| parent.to_string()),
        devices,
        daemon,
        holds: super::hold_views(state),
        ready_tasks,
        review_tasks,
        merging_tasks,
        other_targets: other_targets(state),
        live_sessions: sessions.live,
        parked_sessions: sessions.parked,
        after_failures,
        waiting_on_you,
        flagged,
        next,
        refolded,
        caches,
        awaiting_commits: awaiting_lines(state, awaited),
        at_origin: super::merging_views(state, merges, now_ms)
            .into_iter()
            .filter_map(|(item, merging)| match merging {
                MergingView::AtOrigin(pull_request) => Some(AtOriginView {
                    task: item,
                    title: state.inbox_title(item.into()),
                    pull_request,
                }),
                MergingView::Queued { .. }
                | MergingView::Merging
                | MergingView::AwaitingChecks { .. }
                | MergingView::Checking { .. }
                | MergingView::CheckingTarget { .. } => None,
            })
            .collect(),
        cannot_merge: machine_faults
            .cannot_merge
            .iter()
            .map(|failed| CannotMergeView {
                task: failed.item,
                title: state.inbox_title(failed.item.into()),
                what: wf_daemon::cannot_merge_what(state, failed, merges),
            })
            .collect(),
        unrelated_targets: machine_faults
            .unrelated_targets
            .iter()
            .map(|unrelated| wf_daemon::unrelated_target_notice(state, unrelated).what)
            .collect(),
        missing_targets: machine_faults
            .missing_targets
            .iter()
            .map(|missing| {
                let notice = wf_daemon::missing_target_notice(state, missing);
                format!("{}: {}", notice.title, notice.what)
            })
            .collect(),
        checkout_targets,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use wf_core::autonomy::{Autonomy, StartMode};
    use wf_core::crdt::SetChange;
    use wf_core::event::{AgentDefined, Change, DeviceProfile, EventBody};
    use wf_core::name::{AgentName, HarnessName, Requirement};
    use wf_core::state::Trust;
    use wf_core::testing::*;

    use super::*;

    fn agent(start: StartMode) -> EventBody {
        EventBody::AgentDefined(AgentDefined {
            name: AgentName::new("coder").unwrap(),
            harness: HarnessName::new("opencode").unwrap(),
            model: None,
            instructions: None,
            capabilities: vec![],
            roles: Default::default(),
            autonomy: Autonomy {
                start,
                ..Autonomy::default()
            },
        })
    }

    fn hosting_coder() -> EventBody {
        EventBody::DeviceProfile(DeviceProfile {
            name: "laptop".into(),
            hardware: String::new(),
            agents: BTreeMap::from([(AgentName::new("coder").unwrap(), 1)]),
            max_sessions: 1,
        })
    }

    fn next(fixture: &Fixture, state: &State) -> Option<String> {
        next_with(fixture, state, &MachineFaults::default())
    }

    fn next_with(
        fixture: &Fixture,
        state: &State,
        machine_faults: &MachineFaults,
    ) -> Option<String> {
        next_seeing(fixture, state, machine_faults, None, 0)
    }

    fn next_seeing(
        fixture: &Fixture,
        state: &State,
        machine_faults: &MachineFaults,
        presence: Option<&Presence>,
        now_ms: u64,
    ) -> Option<String> {
        status(
            state,
            &state.dependency_graph(),
            StatusContext {
                removed_by: None,
                machine_faults,
                merges: &[],
                awaited: &[],
                own: Some(fixture.devices[0].key()),
                presence,
                now_ms,
                daemon: true,
                waiting_on_you: 0,
                refolded: false,
                caches: None,
                checkout_targets: Vec::new(),
                inbox: &state.inbox(fixture.founder.key()),
                gh: None,
                untested_nono: None,
            },
        )
        .next
    }

    #[test]
    fn a_flag_prints_and_serializes_as_one_line_with_its_command() {
        let flag = Flag::AgentWithoutDevice {
            agent: FlaggedAgent::Own(AgentName::new("barbara").unwrap()),
        };
        let line = "agent barbara starts automatically but no device hosts it; `wf device edit --agent barbara=1`";
        assert_eq!(flag.to_string(), line);
        assert_eq!(serde_json::to_value(&flag).unwrap(), line);
        let fork = Flag::Fork {
            by: "@ada".to_string(),
            to: "w2".to_string(),
        };
        assert_eq!(
            fork.to_string(),
            "@ada forked this workforce to w2; `wf fork accept w2` follows it"
        );
    }

    fn flagged(fixture: &Fixture, state: &State) -> Vec<String> {
        let view = status(
            state,
            &state.dependency_graph(),
            StatusContext {
                removed_by: None,
                machine_faults: &MachineFaults::default(),
                merges: &[],
                awaited: &[],
                own: Some(fixture.devices[0].key()),
                presence: None,
                now_ms: 0,
                daemon: true,
                waiting_on_you: 0,
                refolded: false,
                caches: None,
                checkout_targets: Vec::new(),
                inbox: &state.inbox(fixture.founder.key()),
                gh: None,
                untested_nono: None,
            },
        );
        view.flagged.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn an_unstaffed_task_is_flagged_with_what_is_missing_and_the_commands_that_help() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Manual));
        fixture.apply(&mut state, 0, 2_001, hosting_coder());
        let task = TaskId::from(fixture.apply(&mut state, 0, 2_002, create("train")).id());
        assert_eq!(flagged(&fixture, &state), Vec::<String>::new());
        let gpu = Requirement::new("gpu").unwrap();
        let requires = edit(task, Change::Requires(SetChange::Add(gpu)));
        fixture.apply(&mut state, 0, 2_003, requires);
        let id = task.short();
        assert_eq!(
            flagged(&fixture, &state),
            [format!(
                "#{id} \"train\" is unstaffed: no agent offers gpu; change what is offered or \
                 required with `wf agent edit <name>`, `wf device edit --hardware …`, `wf task edit {id}`"
            )]
        );
        fixture.apply(&mut state, 0, 2_004, hosting("laptop", "gpu", &["coder"]));
        assert_eq!(flagged(&fixture, &state), Vec::<String>::new());
    }

    #[test]
    fn agents_of_another_member_are_flagged_with_their_principal_and_without_a_command() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply_as_member(&mut state, 2_001, agent(StartMode::Auto));
        let mut flagged = flagged(&fixture, &state);
        flagged.sort();
        assert_eq!(
            flagged,
            [
                "agent @grace/coder starts automatically but no device hosts it",
                "agent coder starts automatically but no device hosts it; `wf device edit --agent coder=1`",
            ]
        );
    }

    #[test]
    fn stored_events_this_version_refuses_are_flagged_with_the_reason() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let lost = wf_core::id::TaskId::from_bytes([9; 32]);
        let refused = fixture.author(&state, 0, 2_000, comment(lost, "lost"));
        state.replay(&refused).unwrap();
        let [flag] = &flagged(&fixture, &state)[..] else {
            panic!("one flag");
        };
        assert!(flag.contains(&refused.id().short()), "{flag}");
        assert!(flag.contains("unknown item"), "{flag}");
    }

    #[test]
    fn keys_of_the_policy_this_version_does_not_read_are_flagged() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        assert_eq!(flagged(&fixture, &state), Vec::<String>::new());
        let newer = format!(
            "{}\n[claim]\nlease = \"5m\"\n",
            wf_core::policy::DEFAULT_POLICY_TOML
        );
        let body = fixture.policy_set(&state, 0, 2_000, &fixture.founder, &newer);
        fixture.apply(&mut state, 0, 2_000, body);
        assert_eq!(state.policy().unwrap().source, newer);
        assert_eq!(
            flagged(&fixture, &state),
            [
                "this version of wf does not read the key `claim` of the policy; update wf if a \
                 newer one set the policy, or remove what it does not read with `wf policy edit`"
            ]
        );
    }

    #[test]
    fn ready_items_that_no_agent_starts_on_its_own_are_pointed_out() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Manual));
        fixture.apply(&mut state, 0, 3_000, hosting_coder());
        fixture.apply(&mut state, 0, 4_000, create("first"));
        fixture.apply(&mut state, 0, 5_000, create("second"));
        assert_eq!(
            next(&fixture, &state).as_deref(),
            Some(
                "2 ready tasks, but no agent starts on its own: `wf agent edit <name> --start auto`"
            )
        );

        fixture.apply(&mut state, 0, 6_000, agent(StartMode::Auto));
        assert_eq!(next(&fixture, &state), None);
    }

    /// A device that runs one session of each of `agents`.
    fn hosting(device: &str, hardware: &str, agents: &[&str]) -> EventBody {
        EventBody::DeviceProfile(DeviceProfile {
            name: device.into(),
            hardware: hardware.into(),
            agents: agents
                .iter()
                .map(|name| (AgentName::new(*name).unwrap(), 1))
                .collect(),
            max_sessions: 1,
        })
    }

    /// The hint on the first device, whose daemon has listened since 0 and heard from the second
    /// one at 0: just after the lease of that one
    /// ran out if it is `gone`, else just before.
    fn next_with_the_other_device(fixture: &Fixture, state: &State, gone: bool) -> Option<String> {
        let lease = u64::try_from(state.lease().as_millis()).unwrap();
        let presence = Presence::new(0, [(fixture.devices[1].key(), 0)]);
        let now_ms = lease + u64::from(gone);
        next_seeing(
            fixture,
            state,
            &MachineFaults::default(),
            Some(&presence),
            now_ms,
        )
    }

    #[test]
    fn an_agent_whose_only_device_is_gone_is_named_with_the_device_and_how_to_run_it_here() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply(&mut state, 0, 2_500, define_agent("ada"));
        fixture.apply(&mut state, 0, 3_000, hosting("mac", "", &["ada"]));
        fixture.apply(&mut state, 1, 3_500, hosting("vm", "", &["coder"]));
        fixture.apply(&mut state, 0, 4_000, create("first"));
        assert_eq!(
            next_with_the_other_device(&fixture, &state, true).as_deref(),
            Some(
                "1 ready task, but coder runs only on vm, which is gone; to run it here too: `wf device edit --agent ada=1 --agent coder=1`"
            )
        );
    }

    #[test]
    fn an_agent_that_could_not_take_the_item_here_is_named_without_a_command() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply(&mut state, 1, 3_000, hosting("vm", "gpu", &["coder"]));
        let item = fixture.apply(&mut state, 0, 4_000, create("first"));
        let gpu = Requirement::new("gpu").unwrap();
        fixture.apply(
            &mut state,
            0,
            5_000,
            edit(
                TaskId::from(item.id()),
                Change::Requires(SetChange::Add(gpu)),
            ),
        );
        assert_eq!(
            next_with_the_other_device(&fixture, &state, true).as_deref(),
            Some("1 ready task, but coder runs only on vm, which is gone")
        );
    }

    #[test]
    fn an_agent_on_another_device_that_is_there_starts_on_its_own() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply(&mut state, 1, 3_000, hosting("vm", "", &["coder"]));
        fixture.apply(&mut state, 0, 4_000, create("first"));
        assert_eq!(next_with_the_other_device(&fixture, &state, false), None);
    }

    #[test]
    fn a_manual_agent_on_a_device_that_is_gone_is_to_be_set_to_auto() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Manual));
        fixture.apply(&mut state, 1, 3_000, hosting("vm", "", &["coder"]));
        fixture.apply(&mut state, 0, 4_000, create("first"));
        assert_eq!(
            next_with_the_other_device(&fixture, &state, true).as_deref(),
            Some(
                "1 ready task, but no agent starts on its own: `wf agent edit <name> --start auto`"
            )
        );
    }

    #[test]
    fn ready_items_whose_agents_have_an_unknown_harness_are_pointed_out() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply(&mut state, 0, 3_000, hosting_coder());
        fixture.apply(&mut state, 0, 4_000, create("first"));
        let opencode = HarnessName::new("opencode").unwrap();
        let faults = MachineFaults {
            harnesses: BTreeMap::from([(
                opencode,
                wf_daemon::HarnessAtFault {
                    fault: HarnessFault::Unknown,
                    since_ms: 0,
                    last_ms: 0,
                    retry: wf_daemon::Retry::Never,
                    what: "used by coder".to_string(),
                },
            )]),
            ..MachineFaults::default()
        };
        assert_eq!(
            next_with(&fixture, &state, &faults).as_deref(),
            Some(
                "1 ready task, but the harness of every agent that could take them is unknown: `wf agent edit <name> --harness …`"
            )
        );
    }

    #[test]
    fn ready_items_are_pointed_out_when_only_some_agents_have_an_unknown_harness() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let defined = |name: &str, harness: &str| {
            EventBody::AgentDefined(AgentDefined {
                name: AgentName::new(name).unwrap(),
                harness: HarnessName::new(harness).unwrap(),
                model: None,
                instructions: None,
                capabilities: vec![],
                roles: Default::default(),
                autonomy: Autonomy {
                    start: StartMode::Auto,
                    ..Autonomy::default()
                },
            })
        };
        fixture.apply(&mut state, 0, 2_000, defined("coder", "opencode"));
        fixture.apply(&mut state, 0, 2_500, defined("tester", "claud-code"));
        fixture.apply(
            &mut state,
            0,
            3_000,
            EventBody::DeviceProfile(DeviceProfile {
                name: "laptop".into(),
                hardware: String::new(),
                agents: BTreeMap::from([
                    (AgentName::new("coder").unwrap(), 1),
                    (AgentName::new("tester").unwrap(), 1),
                ]),
                max_sessions: 2,
            }),
        );
        fixture.apply(&mut state, 0, 4_000, create("first"));
        let faults = MachineFaults {
            harnesses: BTreeMap::from([(
                HarnessName::new("claud-code").unwrap(),
                wf_daemon::HarnessAtFault {
                    fault: HarnessFault::Unknown,
                    since_ms: 0,
                    last_ms: 0,
                    retry: wf_daemon::Retry::Never,
                    what: "used by tester".to_string(),
                },
            )]),
            ..MachineFaults::default()
        };
        assert_eq!(
            next_with(&fixture, &state, &faults).as_deref(),
            Some(
                "some agents that could take ready tasks have an unknown harness: `wf agent edit <name> --harness …`"
            )
        );
    }

    #[test]
    fn what_waits_for_a_commit_says_which_item_commit_and_device() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        let item: wf_core::id::TaskId = fixture
            .apply(&mut state, 0, 2_001, create("Parse it"))
            .id()
            .into();
        let started = fixture.apply(&mut state, 1, 2_002, start_session("coder", item));
        let head = wf_core::session::CommitId::Git(
            "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        );
        fixture.apply(
            &mut state,
            1,
            2_003,
            end_session_at(
                started.id().into(),
                wf_core::session::EndReason::Released,
                head,
            ),
        );
        let named = state.named_commits();
        assert_eq!(named.len(), 1, "{named:?}");
        let awaited = |fetching| AwaitedCommit {
            named: named[0],
            fetching,
        };
        let device = device_label(&state, fixture.devices[1].key());
        let lines = awaiting_lines(&state, &[awaited(Fetching::Underway)]);
        let line = &lines[0];
        assert!(
            line.contains("\"Parse it\": waiting for commit 0123456"),
            "{line}"
        );
        assert!(line.contains("(the work of"), "{line}");
        assert!(line.contains(&device), "{line}");

        let lines = awaiting_lines(
            &state,
            &[awaited(Fetching::Unavailable {
                since_ms: 1_700_000_000_000,
            })],
        );
        let line = &lines[0];
        assert!(line.contains("commit 0123456"), "{line}");
        assert!(line.contains("is unavailable"), "{line}");
        assert!(line.contains(&format!("{device} named it")), "{line}");
        assert!(line.contains("since 2023-11-14"), "{line}");
        assert!(!line.contains("waiting"), "{line}");
    }

    #[test]
    fn a_device_is_there_until_its_lease_runs_out_and_unknown_without_a_daemon() {
        let fixture = Fixture::new(2);
        let state = fixture.state();
        let (own, other) = (fixture.devices[0].key(), fixture.devices[1].key());
        let lease = u64::try_from(state.lease().as_millis()).unwrap();
        let started = 1_700_000_000_000;
        let heard = started + 1_000;
        let presence = Presence::new(started, [(other, heard)]);
        let of = |device, presence, now_ms| {
            DevicePresence::of(&state, device, Some(own), presence, now_ms)
        };
        assert_eq!(of(own, Some(&presence), heard), DevicePresence::ThisDevice);
        assert_eq!(of(other, None, heard), DevicePresence::Unknown);
        let last_seen = Some(timestamp_ms(heard));
        assert_eq!(
            of(other, Some(&presence), heard + lease),
            DevicePresence::There { last_seen }
        );
        assert_eq!(
            of(other, Some(&presence), heard + lease + 1),
            DevicePresence::Gone { last_seen }
        );
        let never_heard = Presence::new(started, []);
        assert_eq!(
            of(other, Some(&never_heard), started + lease),
            DevicePresence::There { last_seen: None },
            "the daemon has not run for a lease"
        );
        assert_eq!(
            of(other, Some(&never_heard), started + lease + 1),
            DevicePresence::Gone { last_seen: None }
        );
        let json = serde_json::to_value(DeviceStatus {
            name: "vm".into(),
            presence: DevicePresence::Gone { last_seen },
        })
        .unwrap();
        assert_eq!(json["presence"], "gone");
        assert_eq!(json["last_seen"], "2023-11-14T22:13:21Z");
    }
    #[test]
    fn a_removed_device_is_listed_last_with_who_removed_it_and_how_many_of_its_events_are_void() {
        let fixture = Fixture::new(3);
        let mut state = fixture.state();
        fixture.apply(&mut state, 1, 2_000, hosting("lost", "", &[]));
        fixture.apply(&mut state, 2, 2_001, hosting("vm", "", &[]));
        let mut before = state.clone();
        let removal = fixture.remove_device(0, fixture.devices[1].key());
        fixture.apply(&mut state, 0, 3_000, removal);
        let removed = |state: &State| {
            let views = crate::devices::device_views(state, fixture.devices[0].key(), None, 0);
            let table = crate::render::devices(&views);
            assert!(table.contains("lost (removed)"), "{table}");
            let last = views.into_iter().next_back().unwrap();
            assert_eq!(last.name.as_deref(), Some("lost"));
            assert!(table.contains("removed by @ada"), "{table}");
            last.presence
        };
        let DevicePresence::Removed { removal, .. } = removed(&state) else {
            panic!("the last one was removed");
        };
        assert_eq!(removal.to_string(), "removed by @ada");

        // Two events it wrote without anyone hearing of them arrive after all.
        for now_ms in [2_500, 2_501] {
            let late = fixture.apply(&mut before, 1, now_ms, create("late"));
            state.receive(late, Trust::Untrusted).unwrap();
        }
        let presence = removed(&state);
        let json = serde_json::to_value(DeviceStatus {
            name: "lost".into(),
            presence,
        })
        .unwrap();
        assert_eq!(json["presence"], "removed");
        assert_eq!(json["removed_by"], "@ada");
        assert_eq!(json["void_events"], 2);
        assert_eq!(json["at"], "1970-01-01T00:00:03Z");
    }

    #[test]
    fn an_agent_only_a_removed_device_hosts_is_flagged() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, agent(StartMode::Auto));
        fixture.apply(&mut state, 1, 2_001, hosting("vm", "", &["coder"]));
        assert_eq!(flagged(&fixture, &state), Vec::<String>::new());
        let removal = fixture.remove_device(0, fixture.devices[1].key());
        fixture.apply(&mut state, 0, 3_000, removal);
        assert_eq!(
            flagged(&fixture, &state),
            [
                "agent coder starts automatically but no device hosts it; `wf device edit --agent coder=1`"
            ]
        );
    }
}
