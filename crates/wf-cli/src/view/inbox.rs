//! `wf inbox`: what waits on the principal.

use serde::Serialize;
use wf_core::id::{ItemId, SessionId};
use wf_core::identity::DeviceKey;
use wf_core::inbox::{InboxEntry, InboxKind, permission_waits};
use wf_core::session::HarnessFault;
use wf_core::state::State;
use wf_core::target::TargetMove;
use wf_daemon::proto::HeldPermission;
use wf_daemon::{
    CannotMerge, ConfigAtFault, ConfigFault, ForgeUnusable, MachineFaults, MergeProgress,
    PushNotOnOrigin, Retry, RewrittenOrigin, UnrelatedTarget,
};

#[derive(Serialize)]
pub struct InboxEntryView {
    pub kind: InboxKind,
    pub item: Option<ItemId>,
    pub session: Option<SessionId>,
    pub title: String,
    pub what: String,
    /// Permission requests only: why each decider of the machine passed it on, as `decider: why`.
    pub passed: Vec<String>,
    /// Pull requests that wait at the origin only: the pull request.
    pub url: Option<String>,
}

/// What the daemon keeps that may wait on the principal: the permission requests it holds, what
/// is wrong with its machine, and where approved work is on its way to the target.
#[derive(Clone, Copy)]
pub struct DaemonKept<'a> {
    pub held: &'a [HeldPermission],
    pub machine_faults: &'a MachineFaults,
    pub merges: &'a [MergeProgress],
}

/// What waits on the principal of `own`: what the state says, and what the daemon keeps.
pub fn inbox_views(state: &State, own: DeviceKey, kept: DaemonKept) -> Vec<InboxEntryView> {
    let DaemonKept {
        held,
        machine_faults,
        merges,
    } = kept;
    let mut entries: Vec<InboxEntryView> = inbox_of(state, own)
        .into_iter()
        .map(|entry| InboxEntryView {
            kind: entry.waiting.kind(),
            item: Some(entry.item),
            session: None,
            title: state.inbox_title(entry.item),
            what: state.what_waits(&entry),
            passed: Vec::new(),
            url: None,
        })
        .collect();
    entries.extend(super::waiting_at_origin(state, merges).into_iter().map(
        |(item, pull_request)| InboxEntryView {
            kind: InboxKind::AtOrigin,
            item: Some(item.into()),
            session: None,
            title: state.inbox_title(item.into()),
            what: pull_request.what_waits(),
            passed: Vec::new(),
            url: Some(pull_request.url),
        },
    ));
    entries.extend(
        lost_pushes(state, own)
            .iter()
            .map(|push| lost_push_view(state, push)),
    );
    entries.extend(
        machine_faults
            .push_not_on_origin
            .iter()
            .map(|push| push_not_on_origin_view(state, push)),
    );
    entries.extend(held.iter().map(|request| {
        let session = state.session(request.session);
        InboxEntryView {
            kind: InboxKind::Permission,
            item: session.map(|session| session.task().into()),
            session: Some(request.session),
            title: session.map_or_else(String::new, |session| {
                state.inbox_title(session.task().into())
            }),
            what: permission_waits(
                session.map(|session| session.agent().name.as_str()),
                &request.what,
                request.session,
            ),
            passed: request.passed.clone(),
            url: None,
        }
    }));
    entries.extend(
        machine_faults
            .cannot_merge
            .iter()
            .map(|failed| cannot_merge_view(state, failed)),
    );
    entries.extend(machine_fault_views(machine_faults));
    entries.extend(
        machine_faults
            .unrelated_target
            .iter()
            .map(|unrelated| unrelated_target_view(state, unrelated)),
    );
    entries.extend(
        machine_faults
            .rewritten_origin
            .iter()
            .map(|rewritten| rewritten_origin_view(state, rewritten)),
    );
    entries
}

/// How many entries of [`inbox_views`] hold work up, without building them: all but mentions,
/// which are information (SPEC section 8).
pub fn waiting_on_you(state: &State, own: DeviceKey, kept: DaemonKept) -> usize {
    let waiting = inbox_of(state, own)
        .iter()
        .filter(|entry| entry.waiting.kind() != InboxKind::Mention)
        .count();
    waiting
        + super::waiting_at_origin(state, kept.merges).len()
        + lost_pushes(state, own).len()
        + kept.held.len()
        + kept.machine_faults.count()
}

fn target_name(state: &State) -> &str {
    state.policy().map_or("the target", |document| {
        document.policy.merge.target.as_str()
    })
}

/// The pushes of the principal of `own` that lost a fork of the target.
/// What the state says waits on the principal of `own`: [`State::inbox`] for them.
pub fn inbox_of(state: &State, own: DeviceKey) -> Vec<InboxEntry> {
    state
        .principal_of(&own)
        .map_or_else(Vec::new, |principal| state.inbox(principal))
}

pub fn lost_pushes(state: &State, own: DeviceKey) -> Vec<TargetMove> {
    state
        .principal_of(&own)
        .map_or_else(Vec::new, |principal| state.lost_pushes(principal))
}

/// The entry for a push that lost a fork of the target: another device moved it from the same
/// commit first, so the pushed commit is not in it.
pub fn lost_push_view(state: &State, push: &TargetMove) -> InboxEntryView {
    let target = target_name(state);
    InboxEntryView {
        kind: InboxKind::LostPush,
        item: None,
        session: None,
        title: format!("The push of {} to {target} lost", push.commit.short()),
        what: format!(
            "rebase it onto {target}, such as with `git pull --rebase`, and push again: another \
             device moved {target} from {} before the push from {}. If it rewrites {target} on \
             purpose, `wf target adopt {}`",
            push.onto.short(),
            super::device_name(state, push.device),
            push.commit.short()
        ),
        passed: Vec::new(),
        url: None,
    }
}

/// The entry for a push of the principal to `wf` in merge mode `origin`, where only the origin
/// moves the target: the daemon put the target back, and the push waits until the origin has it.
pub fn push_not_on_origin_view(state: &State, push: &PushNotOnOrigin) -> InboxEntryView {
    let target = target_name(state);
    let (commit, tip) = (push.commit.short(), push.tip.short());
    InboxEntryView {
        kind: InboxKind::LostPush,
        item: None,
        session: None,
        title: format!("The push of {commit} to {target} of wf is not on the origin"),
        what: format!(
            "push to origin instead, such as with `git push origin {target}`: with `[merge] mode \
             = \"origin\"` only the origin moves {target}, so wf's repository is back at {tip}, \
             and {commit} comes in once the origin has it. Since {}",
            timestamp(push.since_ms)
        ),
        passed: Vec::new(),
        url: None,
    }
}

/// The entry for a target of the origin that does not go on from the tip the log names: a force
/// push, which wf does not follow by itself.
pub fn rewritten_origin_view(state: &State, rewritten: &RewrittenOrigin) -> InboxEntryView {
    let target = target_name(state);
    let (origin, tip) = (rewritten.origin.short(), rewritten.tip.short());
    InboxEntryView {
        kind: InboxKind::RewrittenOrigin,
        item: None,
        session: None,
        title: format!("{target} of the origin was rewritten"),
        what: format!(
            "{target} of the origin is at {origin}, which does not go on from {tip}, where wf has \
             it, and wf does not follow a rewrite by itself. If it was rewritten on purpose, `wf \
             target adopt {origin}`; if not, push {tip} back to the origin. Since {}",
            timestamp(rewritten.since_ms)
        ),
        passed: Vec::new(),
        url: None,
    }
}

/// The entry for a target branch that shares no history with the tip the log names: no merge
/// starts until the principal says which is right.
pub fn unrelated_target_view(state: &State, unrelated: &UnrelatedTarget) -> InboxEntryView {
    let target = target_name(state);
    let (branch, tip) = (unrelated.branch.short(), unrelated.tip.short());
    InboxEntryView {
        kind: InboxKind::UnrelatedTarget,
        item: None,
        session: None,
        title: format!("{target} has no history in common with the log"),
        what: format!(
            "no merge starts: {target} of wf's repository is at {branch}, the log says {tip}, and \
             they share no history. If it was rewritten on purpose, `wf target adopt {branch}`; \
             if not, put it back: `git -C <wf>/git update-ref refs/heads/{target} {tip}`. Since {}",
            timestamp(unrelated.since_ms)
        ),
        passed: Vec::new(),
        url: None,
    }
}

/// The entry for approved work this device could not merge: it waits on the principal until it
/// merges.
pub fn cannot_merge_view(state: &State, failed: &CannotMerge) -> InboxEntryView {
    InboxEntryView {
        kind: InboxKind::CannotMerge,
        item: Some(failed.item.into()),
        session: None,
        title: state.inbox_title(failed.item.into()),
        what: cannot_merge_what(state, failed),
        passed: Vec::new(),
        url: None,
    }
}

/// What keeps the approved work of an item from merging on this device, and when it is tried
/// again.
pub fn cannot_merge_what(state: &State, failed: &CannotMerge) -> String {
    let target = target_name(state);
    let times = match failed.failures {
        1 => "once".to_string(),
        failures => format!("{failures} times"),
    };
    format!(
        "{} cannot be merged into {target} on this device; fix what fails, and it merges when it \
         is tried again at {}. Failed {times} since {}: {}",
        failed.commit.short(),
        timestamp(failed.retry_ms),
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
    /// In one line, as the inbox of the command line prints it.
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

    /// In paragraphs of markdown, with times as `when` tells them and the error as code, broken
    /// into lines of at most `width` columns.
    pub fn paragraphs(&self, when: &dyn Fn(u64) -> String, width: usize) -> Vec<String> {
        let mut paragraphs = vec![
            format!("{}.", capitalized(&self.todo)),
            format!("{}.", capitalized(&self.next_try(when))),
        ];
        match &self.said {
            Said::Error(error) => {
                let options = textwrap::Options::new(width.max(1)).break_words(true);
                let lines = textwrap::wrap(error.trim(), options).join("\n");
                paragraphs.push(format!(
                    "Since {}, it failed with:\n\n~~~~\n{lines}\n~~~~",
                    when(self.since_ms)
                ));
            }
            Said::Note(note) => {
                paragraphs.push(format!("Since {}: {}", when(self.since_ms), note.trim()))
            }
        }
        paragraphs
    }

    fn next_try(&self, when: &dyn Fn(u64) -> String) -> String {
        match self.retry {
            Retry::Never => self.blocked.clone(),
            Retry::At(at_ms) => format!("its agents are tried again at {}", when(at_ms)),
        }
    }
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// One entry for each thing wrong with the machine, however many sessions it ended: what it is
/// and what the principal does about it.
pub fn machine_fault_views(faults: &MachineFaults) -> Vec<InboxEntryView> {
    machine_fault_notices(faults)
        .into_iter()
        .map(|(title, notice)| InboxEntryView {
            kind: InboxKind::MachineFault,
            item: None,
            session: None,
            title,
            what: notice.what(),
            passed: Vec::new(),
            url: None,
        })
        .collect()
}

/// Each thing wrong with the machine, under its title.
pub fn machine_fault_notices(faults: &MachineFaults) -> Vec<(String, FaultNotice)> {
    let mut entries: Vec<(String, FaultNotice)> = faults
        .out_of_space
        .iter()
        .map(|full| {
            (
                "The disk is full".to_string(),
                FaultNotice {
                    todo: "free space on this machine, such as with `cargo clean` in old agent \
                           repositories"
                        .to_string(),
                    retry: Retry::Never,
                    blocked: "nothing is started until there is".to_string(),
                    since_ms: full.since_ms,
                    said: Said::Error(format!("could not write {}", full.what)),
                },
            )
        })
        .collect();
    entries.extend(faults.config.iter().map(config_notice));
    entries.extend(faults.origin_unreachable.iter().map(|unreachable| {
        (
            "The origin cannot be reached".to_string(),
            FaultNotice {
                todo: "check the network, and the credentials for the origin on this machine (an \
                       ssh agent, a credential helper)"
                    .to_string(),
                retry: Retry::Never,
                blocked: "the target does not follow the origin until then; it is fetched again \
                          every minute"
                    .to_string(),
                since_ms: unreachable.since_ms,
                said: Said::Error(unreachable.what.clone()),
            },
        )
    }));
    entries.extend(faults.forge_unusable.iter().map(forge_unusable_notice));
    entries.extend(faults.harnesses.iter().map(|(harness, fault)| {
        let (title, todo) = match fault.fault {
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
                    "give its agents a known harness with `wf agent edit <name> --harness …`, or \
                     add a command for {harness} to the machine config"
                ),
            ),
            HarnessFault::Unreachable => (
                format!("{harness} cannot be reached"),
                format!("check that {harness} is installed and starts on this machine"),
            ),
        };
        let said = match fault.fault {
            HarnessFault::Unknown => Said::Note(fault.what.clone()),
            HarnessFault::LoginLapsed | HarnessFault::UsageLimit | HarnessFault::Unreachable => {
                Said::Error(fault.what.clone())
            }
        };
        (
            title,
            FaultNotice {
                todo,
                retry: fault.retry,
                blocked: "its agents do not start until then".to_string(),
                since_ms: fault.since_ms,
                said,
            },
        )
    }));
    entries
}

fn config_notice(at_fault: &ConfigAtFault) -> (String, FaultNotice) {
    let blocked = "no agent starts until then, and sessions the daemon left live resume once it \
                   is"
    .to_string();
    match &at_fault.fault {
        ConfigFault::Unreadable { what } => (
            "The machine config cannot be read".to_string(),
            FaultNotice {
                todo: "fix the machine config; notifications and permission deciders wait for it \
                       too"
                .to_string(),
                retry: Retry::Never,
                blocked,
                since_ms: at_fault.since_ms,
                said: Said::Error(what.clone()),
            },
        ),
        ConfigFault::NoFence => (
            "Agents run in Fence, which is not installed".to_string(),
            FaultNotice {
                todo: "install Fence on the daemon's PATH, or set `kind = \"off\"` or \
                       `\"external\"` under `[sandbox]` in the machine config"
                    .to_string(),
                retry: Retry::Never,
                blocked,
                since_ms: at_fault.since_ms,
                said: Said::Note("`fence` is not on the daemon's PATH".to_string()),
            },
        ),
    }
}

fn forge_unusable_notice(unusable: &ForgeUnusable) -> (String, FaultNotice) {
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
