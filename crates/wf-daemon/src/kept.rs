//! What only the daemon knows and that waits on the principal, in words: what is wrong with its
//! machine, a push the target lost, a target that is missing, a target or an origin that went its own
//! way, and approved work
//! it could not merge or whose pull request waits at the origin. `wf inbox`, `wf status`, the
//! dashboard and the notifications say it alike.

use serde::Serialize;
use wf_core::id::TaskId;
use wf_core::inbox::InboxKind;
use wf_core::item::{TaskEntry, TaskState};
use wf_core::lifecycle::OriginWait;
use wf_core::name::HarnessName;
use wf_core::policy::{BranchName, MergeMode};
use wf_core::session::{CommitId, HarnessFault};
use wf_core::state::State;
use wf_core::target::TargetMove;
use wf_vcs::Upstream;

use crate::machine_config::Notice;
use crate::sandbox::SandboxFault;
use crate::{
    AutoMerge, CannotMerge, ConfigAtFault, ConfigFault, ForgeUnusable, HarnessAtFault,
    MachineFaults, MergeProgress, MergeStep, MissingTarget, NoGitIdentity, OriginUnreachable,
    OutOfSpace, PushNotOnOrigin, Retry, RewrittenOrigin, UnrelatedTarget,
};

/// `wf target adopt <commit>` for `target`, naming the target unless it is the policy's.
fn adopt_command(state: &State, target: &BranchName, commit: CommitId) -> String {
    let is_policy_target = state
        .policy()
        .is_some_and(|document| document.policy.merge.target == *target);
    if is_policy_target {
        format!("wf target adopt {}", commit.short())
    } else {
        format!("wf target adopt {} --target {target}", commit.short())
    }
}

/// The entry for a push that lost a fork of the target: another device moved it from the same
/// commit first, so the pushed commit is not in it.
pub fn lost_push_notice(state: &State, push: &TargetMove) -> Notice {
    let target = &push.target;
    let upstream = state.policy().map_or(Upstream::Wf, |document| {
        (&document.policy.merge.mode).into()
    });
    Notice {
        kind: InboxKind::LostPush,
        item: None,
        title: format!("The push of {} to {target} lost", push.commit.short()),
        what: format!(
            "rebase it onto {target} with `{}`, and push again: another \
             device moved {target} from {} before the push from {}. If it rewrites {target} on \
             purpose, `{}`",
            upstream.rebase_command(target.as_str(), Some(state.lost_from(push))),
            push.onto.short(),
            state.device_name(push.device),
            adopt_command(state, target, push.commit)
        ),
    }
}

/// The entry for a push of the principal to `wf` in merge mode `origin`, where only the origin
/// moves the target: the daemon put the target back, and the push waits until the origin has it.
pub fn push_not_on_origin_notice(push: &PushNotOnOrigin) -> Notice {
    let target = &push.target;
    let (commit, tip) = (push.commit.short(), push.tip.short());
    Notice {
        kind: InboxKind::LostPush,
        item: None,
        title: format!("The push of {commit} to {target} of wf is not on the origin"),
        what: format!(
            "push to origin instead, such as with `git push origin {target}`: with `[merge] mode \
             = \"origin\"` only the origin moves {target}, so wf's repository is back at {tip}, \
             and {commit} comes in once the origin has it. Since {}",
            timestamp(push.since_ms)
        ),
    }
}

/// The entry for a target of the origin that does not go on from the tip the log names: a force
/// push, which wf does not follow by itself.
pub fn rewritten_origin_notice(state: &State, rewritten: &RewrittenOrigin) -> Notice {
    let target = &rewritten.target;
    let (origin, tip) = (rewritten.origin.short(), rewritten.tip.short());
    let adopt = adopt_command(state, target, rewritten.origin);
    Notice {
        kind: InboxKind::RewrittenOrigin,
        item: None,
        title: format!("{target} of the origin was rewritten"),
        what: format!(
            "{target} of the origin is at {origin}, which does not go on from {tip}, where wf has \
             it, and wf does not follow a rewrite by itself. If it was rewritten on purpose, \
             `{adopt}`; if not, push {tip} back to the origin. Since {}",
            timestamp(rewritten.since_ms)
        ),
    }
}

/// The entry for the target of a task that is not there: nothing of its tasks goes on until it is.
pub fn missing_target_notice(state: &State, missing: &MissingTarget) -> Notice {
    let target = &missing.target;
    let mode = state.policy().map(|document| &document.policy.merge.mode);
    let (place, remote) = match mode {
        Some(MergeMode::Origin { .. }) => ("at the origin", "origin"),
        Some(MergeMode::Local) | None => ("in wf's repository", "wf"),
    };
    Notice {
        kind: InboxKind::MissingTarget,
        item: None,
        title: format!("There is no branch {target} {place}"),
        what: format!(
            "tasks have {target} as their target, and no work on them starts or merges without \
             it: `git push {remote} {target}` from your checkout, after `git branch {target} \
             <commit>` if it is not there either. Since {}",
            timestamp(missing.since_ms)
        ),
    }
}

/// The entry for a target branch that shares no history with the tip the log names: no merge into
/// it starts until the principal says which is right.
pub fn unrelated_target_notice(state: &State, unrelated: &UnrelatedTarget) -> Notice {
    let target = &unrelated.target;
    let (branch, tip) = (unrelated.branch.short(), unrelated.tip.short());
    let adopt = adopt_command(state, target, unrelated.branch);
    Notice {
        kind: InboxKind::UnrelatedTarget,
        item: None,
        title: format!("{target} has no history in common with the log"),
        what: format!(
            "no merge into {target} starts: {target} of wf's repository is at {branch}, the log says {tip}, and \
             they share no history. If it was rewritten on purpose, `{adopt}`; \
             if not, put it back: `git -C <wf>/git update-ref refs/heads/{target} {tip}`. Since {}",
            timestamp(unrelated.since_ms)
        ),
    }
}

/// The entry for approved work this device could not merge: it waits on the principal until it
/// merges. `merges` is what is in the merge now.
pub fn cannot_merge_notice(
    state: &State,
    failed: &CannotMerge,
    merges: &[MergeProgress],
) -> Notice {
    Notice {
        kind: InboxKind::CannotMerge,
        item: Some(failed.item.into()),
        title: state.inbox_title(failed.item.into()),
        what: cannot_merge_what(state, failed, merges),
    }
}

/// What keeps the approved work of an item from merging on this device, on a line that stands by
/// itself: that it cannot be merged, and [`cannot_merge_to_do`].
pub fn cannot_merge_what(state: &State, failed: &CannotMerge, merges: &[MergeProgress]) -> String {
    let target = state
        .target_of_id(failed.item)
        .map_or("its target", BranchName::as_str);
    format!(
        "{} cannot be merged into {target} on this device; {}",
        failed.commit.short(),
        cannot_merge_to_do(failed, merges)
    )
}

/// When approved work that cannot be merged is tried again, or that it is being tried, as `merges`
/// says, and what failed.
pub fn cannot_merge_to_do(failed: &CannotMerge, merges: &[MergeProgress]) -> String {
    let times = match failed.failures {
        1 => "once".to_string(),
        failures => format!("{failures} times"),
    };
    let retry = if merges
        .iter()
        .any(|merge| merge.item == failed.item && merge.step.is_in_merge_task())
    {
        "the merge is being tried again now".to_string()
    } else {
        format!(
            "fix what fails, and it merges when it is tried again at {}",
            timestamp(failed.retry_ms)
        )
    };
    format!(
        "{retry}. Failed {times} since {}: {}",
        timestamp(failed.since_ms),
        failed.why.trim()
    )
}

/// What the daemon knows of one thing wrong with the machine: what the principal does about it,
/// what stands still until then, and what was said when it first happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FaultNotice {
    pub todo: String,
    pub retry: Retry,
    /// What stands still while `retry` is [`Retry::Never`].
    pub blocked: String,
    pub since_ms: u64,
    pub said: Said,
}

/// What a fault came with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Said {
    /// The error of the harness or the disk, as it was reported.
    Error(String),
    /// What wf found out itself.
    Note(String),
}

impl FaultNotice {
    /// Its entry of the inbox, under `title`.
    pub fn entry(&self, title: String) -> Notice {
        Notice {
            kind: InboxKind::MachineFault,
            item: None,
            title,
            what: self.what(),
        }
    }

    /// In one line, as `wf inbox` and a notification say it.
    pub fn what(&self) -> String {
        let said = match &self.said {
            Said::Error(text) | Said::Note(text) => text,
        };
        format!(
            "{}; {}. Since {}: {said}",
            self.todo,
            self.next_try(&timestamp),
            timestamp(self.since_ms)
        )
    }

    /// When its agents are tried again, with times as `when` tells them, or what stands still.
    pub fn next_try(&self, when: &dyn Fn(u64) -> String) -> String {
        match self.retry {
            Retry::Never => self.blocked.clone(),
            Retry::At(at_ms) => format!("its agents are tried again at {}", when(at_ms)),
        }
    }
}

/// Each thing wrong with the machine, under its title.
pub fn machine_fault_notices(faults: &MachineFaults) -> Vec<(String, FaultNotice)> {
    (faults.out_of_space.iter().map(out_of_space_notice))
        .chain(faults.config.iter().map(config_notice))
        .chain(faults.no_git_identity.iter().map(no_git_identity_notice))
        .chain(
            faults
                .origin_unreachable
                .iter()
                .map(origin_unreachable_notice),
        )
        .chain(faults.forge_unusable.iter().map(forge_unusable_notice))
        .chain(
            faults
                .harnesses
                .iter()
                .map(|(harness, at_fault)| harness_notice(harness, at_fault)),
        )
        .collect()
}

pub(crate) fn out_of_space_notice(full: &OutOfSpace) -> (String, FaultNotice) {
    (
        "The disk is full".to_string(),
        FaultNotice {
            todo: "free space on this machine, such as with `cargo clean` in old agent \
                   repositories"
                .to_string(),
            retry: Retry::Never,
            blocked: "nothing is started until there is".to_string(),
            since_ms: full.since_ms,
            said: Said::Error(full.what.clone()),
        },
    )
}

pub(crate) fn no_git_identity_notice(missing: &NoGitIdentity) -> (String, FaultNotice) {
    (
        format!("Git has no `{}` on this machine", missing.key),
        FaultNotice {
            todo: wf_vcs::set_for_account(&missing.key).to_string(),
            retry: Retry::Never,
            blocked: "no agent starts work here until then".to_string(),
            since_ms: missing.since_ms,
            said: Said::Note("agents cannot commit without it".to_string()),
        },
    )
}

pub(crate) fn origin_unreachable_notice(unreachable: &OriginUnreachable) -> (String, FaultNotice) {
    (
        "The origin cannot be reached".to_string(),
        FaultNotice {
            todo: "check the network, and the credentials for the origin on this machine (an ssh \
                   agent, a credential helper)"
                .to_string(),
            retry: Retry::Never,
            blocked: "the target does not follow the origin until then; it is fetched again every \
                      minute"
                .to_string(),
            since_ms: unreachable.since_ms,
            said: Said::Error(unreachable.what.clone()),
        },
    )
}

pub(crate) fn harness_notice(
    harness: &HarnessName,
    at_fault: &HarnessAtFault,
) -> (String, FaultNotice) {
    let (title, todo) = match at_fault.fault {
        HarnessFault::LoginLapsed => (
            format!("The login of {harness} has lapsed"),
            format!("log in to {harness} again on this machine"),
        ),
        HarnessFault::UsageLimit => (
            format!("{harness} hit its usage limit"),
            format!("wait for the usage limit of {harness} to reset, or raise it"),
        ),
        HarnessFault::Unknown => (
            format!("{harness} is not a harness wf knows how to start"),
            format!(
                "give its agents a known harness with `wf agent edit <name> --harness …`, or add \
                 a command for {harness} to the machine config"
            ),
        ),
        HarnessFault::Unreachable => (
            format!("{harness} cannot be reached"),
            format!("check that {harness} is installed and starts on this machine"),
        ),
    };
    let said = match at_fault.fault {
        HarnessFault::Unknown => Said::Note(at_fault.what.clone()),
        HarnessFault::LoginLapsed | HarnessFault::UsageLimit | HarnessFault::Unreachable => {
            Said::Error(at_fault.what.clone())
        }
    };
    (
        title,
        FaultNotice {
            todo,
            retry: at_fault.retry,
            blocked: "its agents do not start until then".to_string(),
            since_ms: at_fault.since_ms,
            said,
        },
    )
}

pub(crate) fn config_notice(at_fault: &ConfigAtFault) -> (String, FaultNotice) {
    let blocked = "no agent starts until then, and sessions the daemon left live resume once it \
                   is"
    .to_string();
    match &at_fault.fault {
        ConfigFault::Unreadable { what } => (
            "The machine config cannot be read".to_string(),
            FaultNotice {
                todo: "fix the machine config; permission deciders wait for it too".to_string(),
                retry: Retry::Never,
                blocked,
                since_ms: at_fault.since_ms,
                said: Said::Error(what.clone()),
            },
        ),
        ConfigFault::NoSandbox(fault) => (
            match fault {
                SandboxFault::NotSetUp => "No sandbox is set up for agents".to_string(),
                SandboxFault::Command { .. } => "The sandbox of agents does not work".to_string(),
            },
            FaultNotice {
                todo: fault.remedy().to_string(),
                retry: Retry::Never,
                blocked,
                since_ms: at_fault.since_ms,
                said: Said::Note(fault.to_string()),
            },
        ),
    }
}

pub(crate) fn forge_unusable_notice(unusable: &ForgeUnusable) -> (String, FaultNotice) {
    (
        "Pull requests cannot be followed at the origin".to_string(),
        FaultNotice {
            todo: "check that `gh` is installed and logged in on this machine (`gh auth status`), \
                   that its account may open pull requests in the origin, and the network"
                .to_string(),
            retry: Retry::Never,
            blocked: "no pull request is opened or followed until then; GitHub is asked again \
                      every minute"
                .to_string(),
            since_ms: unusable.since_ms,
            said: Said::Error(unusable.what.clone()),
        },
    )
}

fn timestamp(at_ms: u64) -> String {
    jiff::Timestamp::from_millisecond(i64::try_from(at_ms).unwrap_or(i64::MAX))
        .map_or_else(|_| at_ms.to_string(), |at| at.to_string())
}

/// An open pull request at the origin, as the forge last told the daemon.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PullRequestView {
    pub url: String,
    pub waits_for: OriginWait,
    /// Whether it waits for the principal, not for the origin to move on by itself.
    pub waits_on_you: bool,
    /// What the origin said when it refused to turn on auto-merge, which the policy asks for.
    pub auto_merge_refused: Option<String>,
}

impl PullRequestView {
    pub fn new(url: &str, waits_for: OriginWait, auto_merge: &AutoMerge) -> Self {
        Self {
            url: url.to_string(),
            waits_for,
            // As the origin has it, not as the policy asks: auto-merge that did not go on does not
            // merge it by itself, and one the origin refused waits on the principal.
            waits_on_you: match auto_merge {
                AutoMerge::On => waits_for.on_principal(true),
                AutoMerge::Off => waits_for.on_principal(false),
                AutoMerge::Refused { .. } => true,
            },
            auto_merge_refused: match auto_merge {
                AutoMerge::Refused { why } => Some(why.clone()),
                AutoMerge::On | AutoMerge::Off => None,
            },
        }
    }

    /// What it waits for, in a few words; nothing while the origin moves on by itself, as when
    /// its checks run.
    pub fn waits_for_label(&self) -> Option<&'static str> {
        match self.waits_for {
            OriginWait::Origin => None,
            OriginWait::Merge if self.waits_on_you => Some("ready to merge"),
            OriginWait::Merge => Some("merges by itself"),
            OriginWait::Review => Some("a review is required"),
            OriginWait::ChangesRequested => Some("changes were requested"),
            OriginWait::FailingCheck => Some("a check failed"),
            OriginWait::Behind => Some("its branch is behind the target"),
            OriginWait::Draft => Some("it is a draft"),
        }
    }

    /// What waits for the principal, as the inbox says it: `a review is required at the origin:
    /// https://github.com/owner/repo/pull/12`.
    pub fn what_waits(&self) -> String {
        let waits_for = self.waits_for_label().unwrap_or("it waits");
        let to_do = self.what_to_do();
        match &self.auto_merge_refused {
            Some(_) => format!(
                "{waits_for} at the origin, which refused to turn on auto-merge, so it does not \
                 merge by itself: {to_do}"
            ),
            None => format!("{waits_for} at the origin: {to_do}"),
        }
    }

    /// Where the principal goes on with it, without what it waits for: for below
    /// [`Self::heading`].
    pub fn what_to_do(&self) -> String {
        match &self.auto_merge_refused {
            Some(why) => format!(
                "merge it there, or allow auto-merge for the repository, which wf turns on once it \
                 can: {}. The origin said: {why}",
                self.url
            ),
            None => self.url.clone(),
        }
    }

    /// `waits at origin · a review is required · https://github.com/owner/repo/pull/12`.
    pub fn label(&self) -> String {
        format!("{} · {}", self.heading(), self.url)
    }

    /// `waits at origin · a review is required`.
    pub fn heading(&self) -> String {
        let refused = self
            .auto_merge_refused
            .as_ref()
            .map(|_| "auto-merge refused");
        let parts: Vec<&str> = std::iter::once("waits at origin")
            .chain(self.waits_for_label())
            .chain(refused)
            .collect();
        parts.join(" · ")
    }
}

/// The items whose pull request at the origin waits for the principal.
pub fn waiting_at_origin(
    state: &State,
    merges: &[MergeProgress],
) -> Vec<(TaskId, PullRequestView)> {
    merges
        .iter()
        .filter(|merge| in_review(state, merge.item))
        .filter_map(|merge| match &merge.step {
            MergeStep::AtOrigin {
                url,
                waits_for,
                auto_merge,
            } => Some((
                merge.item,
                PullRequestView::new(url, *waits_for, auto_merge),
            )),
            MergeStep::Queued { .. }
            | MergeStep::Merging
            | MergeStep::AwaitingChecks { .. }
            | MergeStep::Checking { .. }
            | MergeStep::CheckingTarget { .. } => None,
        })
        .filter(|(_, pull_request)| pull_request.waits_on_you)
        .collect()
}

/// Whether the log still has `item` in `review`, where its merge or pull request counts: it may
/// have moved on, merged or sent back, before the daemon let go of it.
pub fn in_review(state: &State, item: TaskId) -> bool {
    matches!(state.task(item), Some(TaskEntry::Live(live)) if live.state() == TaskState::Review)
}
