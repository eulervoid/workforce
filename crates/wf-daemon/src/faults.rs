//! What is wrong with this machine: writes and checks that fail for lack of space, and harnesses
//! whose login lapsed or that cannot be reached, a target that is not in `<wf>/git` or was rewritten
//! there so that it shares no history with the tip the log names, and, in merge mode `origin`, an origin that
//! cannot be reached or was rewritten, a forge that cannot be asked about pull requests, and a push
//! to `wf` that the origin does not have; and approved work that this device cannot merge, as when
//! the signer of its merges fails; and a git config without an address for the commits of agents.
//! The daemon remembers since when, so that the inbox tells the
//! principal once what is wrong instead of a comment per session, and so that no session is started
//! that would fail for it. It forgets a fault once the machine is fine again.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use wf_core::id::{HashId, TaskId, WorkforceId};
use wf_core::name::{AgentName, HarnessName};
use wf_core::policy::BranchName;
use wf_core::session::{CommitId, HarnessFault, MachineFault};

use crate::sandbox::SandboxFault;
use crate::space::FullDisk;

/// What is wrong with this machine now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineFaults {
    pub out_of_space: Option<OutOfSpace>,
    /// The harnesses whose sessions cannot run.
    pub harnesses: BTreeMap<HarnessName, HarnessAtFault>,
    /// In the workforce asked about, the target branches of its `<wf>/git` that merges stand still
    /// for.
    pub unrelated_targets: Vec<UnrelatedTarget>,
    /// In the workforce asked about, the targets of its tasks that are not there, so that the
    /// tasks stand still.
    pub missing_targets: Vec<MissingTarget>,
    /// In the workforce asked about, the origin of merge mode `origin`, if it cannot be fetched
    /// from or pushed to.
    pub origin_unreachable: Option<OriginUnreachable>,
    /// In the workforce asked about, the targets of the origin that were rewritten.
    pub rewritten_origins: Vec<RewrittenOrigin>,
    /// In the workforce asked about, the forge of the origin, if no pull request can be opened or
    /// followed through it.
    pub forge_unusable: Option<ForgeUnusable>,
    /// In the workforce asked about, the pushes of the principal to `wf` that the origin does not
    /// have, the latest of each target.
    pub pushes_not_on_origin: Vec<PushNotOnOrigin>,
    /// In the workforce asked about, the approved work this device tried to merge and could not,
    /// by item.
    pub cannot_merge: Vec<CannotMerge>,
    /// The machine config, if no agent can start for it.
    pub config: Option<ConfigAtFault>,
    /// In the workforce asked about, what git lacks to commit the work of its agents.
    pub no_git_identity: Option<NoGitIdentity>,
}

impl MachineFaults {
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// How many things are wrong: the disk, each harness, each target, the origin and so on.
    pub fn count(&self) -> usize {
        usize::from(self.out_of_space.is_some())
            + self.harnesses.len()
            + self.unrelated_targets.len()
            + self.missing_targets.len()
            + usize::from(self.origin_unreachable.is_some())
            + self.rewritten_origins.len()
            + usize::from(self.forge_unusable.is_some())
            + self.pushes_not_on_origin.len()
            + self.cannot_merge.len()
            + usize::from(self.config.is_some())
            + usize::from(self.no_git_identity.is_some())
    }
}

/// What in the machine config keeps every agent from starting, and sessions that a daemon left
/// live from resuming, until the principal fixes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigFault {
    /// The file cannot be read, or is not a config: what it says, with the path and line.
    Unreadable { what: String },
    /// Agents cannot be confined as the config says, or it does not say how.
    NoSandbox(SandboxFault),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigAtFault {
    pub fault: ConfigFault,
    /// When it was first seen, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// The git config of `<wf>/git`, which includes that of the principal's account, has no `key`, so
/// agents could not commit: no work session starts until it has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoGitIdentity {
    /// Such as `user.email`.
    pub key: String,
    /// When it was first missed, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// The origin of merge mode `origin` could not be reached, for the network or the credentials of
/// this machine: the target does not follow it, and nothing is pushed to it, until it can.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OriginUnreachable {
    /// When a fetch or push first failed, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// What git said the first time.
    pub what: String,
}

/// The forge of the origin could not be asked about a pull request, for `gh`, its login or the
/// network: nothing is opened or followed at the origin until it can.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeUnusable {
    /// When asking it first failed, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// What `gh` said the first time.
    pub what: String,
}

/// `target` of the origin is at `origin`, which does not go on from `tip`, the tip the log
/// names: the origin was rewritten (a force push), which the daemon does not take by itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewrittenOrigin {
    pub target: BranchName,
    pub origin: CommitId,
    pub tip: CommitId,
    /// When this was first seen of this commit and tip, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// In merge mode `origin` only the origin moves a target: the principal pushed `commit` to `target`
/// of `wf`, and the daemon put the branch back at `tip`. It waits until the origin has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushNotOnOrigin {
    pub target: BranchName,
    pub commit: CommitId,
    pub tip: CommitId,
    /// When the push was found, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// Approved work of `item` at `commit` that this device could not merge, as `why` says, such as
/// a signer that fails: it waits on the principal until it merges. It is tried again at
/// `retry_ms`, a wait that doubles with each failure up to [`MERGE_RETRY_MAX`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CannotMerge {
    pub item: TaskId,
    pub commit: CommitId,
    /// What failed the last time.
    pub why: String,
    /// When merging this commit first failed, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// How often it failed since.
    pub failures: u32,
    /// When it is tried again, in milliseconds since the Unix epoch, unless the principal asks for
    /// it earlier.
    pub retry_ms: u64,
}

/// The longest a merge that failed waits before it is tried again.
pub const MERGE_RETRY_MAX: Duration = Duration::from_secs(10 * 60);

/// What is wrong in one workforce: with its `<wf>/git` and the git config
/// there, with its origin, and with its merges.
#[derive(Clone, Debug, Default)]
struct WorkforceFaults {
    targets: BTreeMap<BranchName, TargetFaults>,
    origin_unreachable: Option<OriginUnreachable>,
    forge_unusable: Option<ForgeUnusable>,
    cannot_merge: BTreeMap<TaskId, CannotMerge>,
    no_git_identity: Option<NoGitIdentity>,
}

/// What is wrong with one target branch.
#[derive(Clone, Debug, Default)]
struct TargetFaults {
    unrelated: Option<UnrelatedTarget>,
    missing: Option<MissingTarget>,
    rewritten_origin: Option<RewrittenOrigin>,
    push_not_on_origin: Option<PushNotOnOrigin>,
}

/// `target` is the target of a task, and is not in `<wf>/git`, or in merge mode `origin` not at the
/// origin: no work on its tasks starts or merges until it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissingTarget {
    pub target: BranchName,
    /// When a task that needs it was first seen without it, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// The branch `target` of `<wf>/git` has no history in common with the tip the log names, so it can
/// neither follow the log nor be taken for a push, and no merge into it starts until the principal
/// says which of them is right.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnrelatedTarget {
    pub target: BranchName,
    /// Where the branch is.
    pub branch: CommitId,
    /// Where the log says it is.
    pub tip: CommitId,
    /// When this was first seen of this branch and tip, in milliseconds since the Unix epoch.
    pub since_ms: u64,
}

/// The disk the daemon writes to is full.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutOfSpace {
    /// When something first failed for lack of space, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// What failed then, such as a write, with its error, or a check.
    pub what: String,
}

/// A harness whose sessions cannot run. Its agents are started again at `retry`, [`RETRY_HARNESS`]
/// after the failure unless the harness said when it is fine again; the first turn it answers
/// shows that it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAtFault {
    pub fault: HarnessFault,
    /// When a session of the harness first failed for it, in milliseconds since the Unix epoch.
    pub since_ms: u64,
    /// When one last did.
    pub last_ms: u64,
    /// What the harness said then.
    pub what: String,
    /// When its agents are started again.
    pub retry: Retry,
}

/// When the agents of a harness at fault are started again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Retry {
    /// Not until a command is known for the harness.
    Never,
    /// At this time, in milliseconds since the Unix epoch.
    At(u64),
}

/// How long the agents of a harness at fault wait before one is started again, to learn whether
/// the principal has fixed it.
pub const RETRY_HARNESS: Duration = Duration::from_secs(10 * 60);

/// The file a probe writes, in the data directory, to learn whether there is space again.
const PROBE_FILE: &str = ".space-probe";

/// As much as a probe writes: a little more than a session needs to go on.
const PROBE_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub(crate) struct Faults {
    machine: Mutex<MachineFaults>,
    /// The agents each workforce has on a harness that no command is known for. The machine is
    /// at fault for a harness for as long as any workforce has one; locked before `machine`.
    unknown: Mutex<BTreeMap<WorkforceId, BTreeMap<HarnessName, Vec<AgentName>>>>,
    /// What keeps the agents each workforce has to run from being confined. The machine is at fault
    /// for as long as any workforce has some; locked before `machine`.
    without_sandbox: Mutex<BTreeMap<WorkforceId, SandboxFault>>,
    workforces: Mutex<BTreeMap<WorkforceId, WorkforceFaults>>,
    /// Told when the disk is not full any more.
    space_back: Notify,
    /// For the tests: the disks measure as full.
    disks_measure_as_full: AtomicBool,
}

impl Faults {
    /// Remembers that `what` could not be written if `error` says the disk is full; the first
    /// such failure is logged, the ones after it are not. Whether it says so.
    pub(crate) fn note_space(&self, what: &str, error: &(dyn Error + 'static)) -> bool {
        if !is_out_of_space(error) {
            return false;
        }
        self.note_full_disk(format!("could not write {what}: {}", crate::explain(error)));
        true
    }

    /// Remembers that the disk is full, as `what` failed for it; logged the first time.
    pub(crate) fn note_full_disk(&self, what: String) {
        let mut faults = self.lock();
        if faults.out_of_space.is_none() {
            tracing::warn!("the disk is full; nothing moves until there is space: {what}");
            faults.out_of_space = Some(OutOfSpace {
                since_ms: wf_store::now_ms(),
                what,
            });
        }
    }

    /// The first full disk among those that checks write to, with the data in `data_dir`.
    pub(crate) fn full_disk(&self, data_dir: &Path) -> Option<FullDisk> {
        if self.disks_measure_as_full.load(Ordering::Relaxed) {
            return Some(FullDisk {
                directory: data_dir.to_path_buf(),
                free: bytesize::ByteSize::b(0),
            });
        }
        crate::space::full_disk(data_dir)
    }

    pub(crate) fn measure_disks_as_full(&self, full: bool) {
        self.disks_measure_as_full.store(full, Ordering::Relaxed);
    }

    /// Completes once the disk is not known to be full.
    pub(crate) async fn until_space(&self) {
        loop {
            let mut back = std::pin::pin!(self.space_back.notified());
            back.as_mut().enable();
            if self.blocking_all().is_none() {
                return;
            }
            back.await;
        }
    }

    /// Remembers that a session of `harness` failed for `fault`, as `what` says.
    /// Its agents are tried again at `resets_at_ms` if the harness said when it is fine again, else
    /// after [`RETRY_HARNESS`].
    pub(crate) fn note_harness(
        &self,
        harness: &HarnessName,
        fault: HarnessFault,
        what: String,
        resets_at_ms: Option<u64>,
    ) {
        let now_ms = wf_store::now_ms();
        let retry_ms = u64::try_from(RETRY_HARNESS.as_millis()).unwrap_or(u64::MAX);
        let retry = Retry::At(resets_at_ms.unwrap_or(now_ms.saturating_add(retry_ms)));
        let mut faults = self.lock();
        match faults.harnesses.get_mut(harness) {
            Some(known) if known.fault == fault => {
                known.last_ms = now_ms;
                known.retry = retry;
            }
            Some(_) | None => {
                tracing::warn!(
                    "{harness}: {}; its agents are tried again {}: {what}",
                    MachineFault::from(fault).label(),
                    match resets_at_ms {
                        Some(_) => "at the reset".to_string(),
                        None => format!("every {}", humantime::format_duration(RETRY_HARNESS)),
                    }
                );
                faults.harnesses.insert(
                    harness.clone(),
                    HarnessAtFault {
                        fault,
                        since_ms: now_ms,
                        last_ms: now_ms,
                        what,
                        retry,
                    },
                );
            }
        }
    }

    /// Records the harnesses that no command is known for in `workforce`, with the agents that
    /// use each, replacing what it recorded before; the unknown ones are at fault. Logs when one
    /// starts and when one clears, and nothing in between. Other workforces' agents stay.
    pub(crate) fn sync_unknown_harnesses(
        &self,
        workforce: WorkforceId,
        unknown: BTreeMap<HarnessName, Vec<AgentName>>,
    ) {
        let mut by_workforce = self.unknown.lock().unwrap_or_else(|p| p.into_inner());
        if unknown.is_empty() {
            by_workforce.remove(&workforce);
        } else {
            by_workforce.insert(workforce, unknown);
        }
        let mut all: BTreeMap<&HarnessName, Vec<String>> = BTreeMap::new();
        for agents in by_workforce.values().flat_map(BTreeMap::iter) {
            all.entry(agents.0)
                .or_default()
                .extend(agents.1.iter().map(ToString::to_string));
        }
        let now_ms = wf_store::now_ms();
        let mut faults = self.lock();
        let cleared: Vec<_> = faults
            .harnesses
            .iter()
            .filter(|(harness, at_fault)| {
                at_fault.fault == HarnessFault::Unknown && !all.contains_key(*harness)
            })
            .map(|(harness, _)| harness.clone())
            .collect();
        for harness in cleared {
            tracing::info!("{harness} is known again");
            faults.harnesses.remove(&harness);
        }
        for (harness, mut names) in all {
            names.sort();
            names.dedup();
            let what = format!("used by {}", names.join(", "));
            match faults.harnesses.get_mut(harness) {
                Some(known) if known.fault == HarnessFault::Unknown => {
                    known.last_ms = now_ms;
                    known.what = what;
                }
                Some(_) | None => {
                    tracing::warn!(
                        "{harness} is not a harness wf knows how to start; its agents do not \
                         start: {what}"
                    );
                    faults.harnesses.insert(
                        harness.clone(),
                        HarnessAtFault {
                            fault: HarnessFault::Unknown,
                            since_ms: now_ms,
                            last_ms: now_ms,
                            what,
                            retry: Retry::Never,
                        },
                    );
                }
            }
        }
    }

    /// Remembers that `target` of `workforce` is at `branch`, unrelated to the `tip` of the log.
    /// Logged once for each branch and tip, however many passes find it.
    pub(crate) fn note_unrelated_target(
        &self,
        workforce: WorkforceId,
        target: &BranchName,
        branch: CommitId,
        tip: CommitId,
    ) {
        let mut workforces = self.workforces();
        let known = &mut target_faults(&mut workforces, workforce, target).unrelated;
        if known
            .as_ref()
            .is_some_and(|known| (known.branch, known.tip) == (branch, tip))
        {
            return;
        }
        tracing::warn!(
            "{target} is at {branch}, which has no history in common with {tip}, the tip the log \
             names; no merge into it starts until `wf target adopt {}` or {target} is back at {}",
            branch.short(),
            tip.short()
        );
        *known = Some(UnrelatedTarget {
            target: target.clone(),
            branch,
            tip,
            since_ms: wf_store::now_ms(),
        });
    }

    /// Forgets that `target` of `workforce` was unrelated to the tip: a pass found it is not.
    pub(crate) fn target_followed(&self, workforce: WorkforceId, target: &BranchName) {
        if self.of_target(workforce, target, |faults| faults.unrelated.take()) {
            tracing::info!("{target} follows the log again");
        }
    }

    /// Remembers that `target` of `workforce`, which a task needs, is not there. Logged the first
    /// time, until it is.
    pub(crate) fn note_missing_target(&self, workforce: WorkforceId, target: &BranchName) {
        let mut workforces = self.workforces();
        let known = &mut target_faults(&mut workforces, workforce, target).missing;
        if known.is_none() {
            tracing::warn!("there is no branch {target}, so no work on its tasks starts or merges");
            *known = Some(MissingTarget {
                target: target.clone(),
                since_ms: wf_store::now_ms(),
            });
        }
    }

    /// Forgets that `target` of `workforce` was missing: it is there, or no task needs it. Whether
    /// it was.
    pub(crate) fn target_not_missing(&self, workforce: WorkforceId, target: &BranchName) -> bool {
        self.of_target(workforce, target, |faults| faults.missing.take())
    }

    /// Forgets what was wrong with the targets of `workforce` that are not in `followed`: no work
    /// goes into them any more, so nothing looks at them.
    pub(crate) fn retain_targets(&self, workforce: WorkforceId, followed: &BTreeSet<BranchName>) {
        if let Some(faults) = self.workforces().get_mut(&workforce) {
            faults.targets.retain(|target, _| followed.contains(target));
        }
    }

    /// Remembers that the origin of `workforce` could not be reached, as `what` says. Logged the
    /// first time, until it is reached again.
    pub(crate) fn note_origin_unreachable(&self, workforce: WorkforceId, what: String) {
        let mut workforces = self.workforces();
        let known = &mut workforces.entry(workforce).or_default().origin_unreachable;
        if known.is_none() {
            tracing::warn!("the origin cannot be reached; the target does not follow it: {what}");
            *known = Some(OriginUnreachable {
                since_ms: wf_store::now_ms(),
                what,
            });
        }
    }

    /// Forgets that the origin of `workforce` could not be reached: a fetch or push went through,
    /// or the workforce no longer has an origin.
    pub(crate) fn origin_reached(&self, workforce: WorkforceId) {
        if self.of_workforce(workforce, |faults| faults.origin_unreachable.take()) {
            tracing::info!("the origin can be reached again");
        }
    }

    /// Remembers that the forge of the origin of `workforce` could not be asked about a pull
    /// request, as `what` says. Logged the first time, until it can be again.
    pub(crate) fn note_forge_unusable(&self, workforce: WorkforceId, what: String) {
        let mut workforces = self.workforces();
        let known = &mut workforces.entry(workforce).or_default().forge_unusable;
        if known.is_none() {
            tracing::warn!("no pull request can be opened or followed at the origin: {what}");
            *known = Some(ForgeUnusable {
                since_ms: wf_store::now_ms(),
                what,
            });
        }
    }

    /// Forgets that the forge of `workforce` could not be asked: a pass over its pull requests
    /// went through.
    pub(crate) fn forge_usable(&self, workforce: WorkforceId) {
        if self.of_workforce(workforce, |faults| faults.forge_unusable.take()) {
            tracing::info!("pull requests at the origin can be followed again");
        }
    }

    /// Remembers which key the git config lacks for the agents of `workforce` to commit, or that it
    /// lacks none. Logged when that changes.
    pub(crate) fn note_git_identity(&self, workforce: WorkforceId, missing: Option<&str>) {
        let mut workforces = self.workforces();
        let known = &mut workforces.entry(workforce).or_default().no_git_identity;
        if known.as_ref().map(|known| known.key.as_str()) == missing {
            return;
        }
        match missing {
            Some(key) => tracing::warn!(
                "the git config has no `{key}`, so agents cannot commit; no work session starts"
            ),
            None => tracing::info!("the git config has what agents need to commit"),
        }
        *known = missing.map(|key| NoGitIdentity {
            key: key.to_string(),
            since_ms: wf_store::now_ms(),
        });
    }

    /// Remembers that `target` of the origin of `workforce` is at `origin`, which does not go on
    /// from the `tip` of the log. Logged once for each commit and tip.
    pub(crate) fn note_rewritten_origin(
        &self,
        workforce: WorkforceId,
        target: &BranchName,
        origin: CommitId,
        tip: CommitId,
    ) {
        let mut workforces = self.workforces();
        let known = &mut target_faults(&mut workforces, workforce, target).rewritten_origin;
        if known
            .as_ref()
            .is_some_and(|known| (known.origin, known.tip) == (origin, tip))
        {
            return;
        }
        tracing::warn!(
            "{target} of the origin is at {origin}, which does not go on from {tip}, the tip the \
             log names; it is not followed until `wf target adopt {}`",
            origin.short()
        );
        *known = Some(RewrittenOrigin {
            target: target.clone(),
            origin,
            tip,
            since_ms: wf_store::now_ms(),
        });
    }

    /// Forgets that `target` of the origin of `workforce` was rewritten: it goes on from the tip
    /// again, or the workforce no longer follows the origin.
    pub(crate) fn origin_followed(&self, workforce: WorkforceId, target: &BranchName) {
        self.of_target(workforce, target, |faults| faults.rewritten_origin.take());
    }

    /// Remembers that the principal pushed `commit` to `target` of `wf` in `workforce`, which in
    /// merge mode `origin` the daemon put back at `tip`. The latest push replaces an earlier one to
    /// the same target.
    pub(crate) fn note_push_not_on_origin(
        &self,
        workforce: WorkforceId,
        target: &BranchName,
        commit: CommitId,
        tip: CommitId,
    ) {
        tracing::warn!(
            "{target} of wf was pushed to {commit}, which the origin does not have; it is back at \
             {tip}, and the push waits to be pushed to the origin"
        );
        let mut workforces = self.workforces();
        target_faults(&mut workforces, workforce, target).push_not_on_origin =
            Some(PushNotOnOrigin {
                target: target.clone(),
                commit,
                tip,
                since_ms: wf_store::now_ms(),
            });
    }

    /// The commit of the push to `target` of `wf` in `workforce` that the origin does not have, if
    /// any.
    pub(crate) fn push_not_on_origin(
        &self,
        workforce: WorkforceId,
        target: &BranchName,
    ) -> Option<CommitId> {
        let workforces = self.workforces();
        let faults = workforces.get(&workforce)?.targets.get(target)?;
        faults.push_not_on_origin.as_ref().map(|push| push.commit)
    }

    /// Forgets the push to `target` of `wf` in `workforce`: the target has it now, or the workforce
    /// no longer follows an origin.
    pub(crate) fn push_landed(&self, workforce: WorkforceId, target: &BranchName) {
        self.of_target(workforce, target, |faults| faults.push_not_on_origin.take());
    }

    /// Remembers that the approved work of `item` at `commit` in `workforce` could not be merged,
    /// as `why` says, and when to try it again: `first_wait` after the first failure of the
    /// commit, twice as long after each one after it, up to [`MERGE_RETRY_MAX`]. Logged the first
    /// time for the commit, and whenever `why` changes.
    pub(crate) fn note_cannot_merge(
        &self,
        workforce: WorkforceId,
        item: TaskId,
        commit: CommitId,
        why: String,
        first_wait: Duration,
    ) {
        let now_ms = wf_store::now_ms();
        let mut workforces = self.workforces();
        let failures = &mut workforces.entry(workforce).or_default().cannot_merge;
        match failures.get(&item) {
            Some(known) if known.commit == commit => {
                if known.why != why {
                    tracing::warn!("#{} still cannot be merged: {why}", item.short());
                }
            }
            Some(_) | None => {
                tracing::warn!(
                    "#{} cannot be merged; it is tried again: {why}",
                    item.short()
                );
                failures.insert(
                    item,
                    CannotMerge {
                        item,
                        commit,
                        why: why.clone(),
                        since_ms: now_ms,
                        failures: 0,
                        retry_ms: now_ms,
                    },
                );
            }
        }
        let Some(failed) = failures.get_mut(&item) else {
            return;
        };
        failed.why = why;
        failed.failures = failed.failures.saturating_add(1);
        let doublings = failed.failures.saturating_sub(1).min(31);
        let wait = first_wait
            .saturating_mul(1 << doublings)
            .min(MERGE_RETRY_MAX);
        failed.retry_ms =
            now_ms.saturating_add(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
    }

    /// Makes the approved work of `item` in `workforce`, which could not be merged, due to be tried
    /// again now, and says which commit that is; `None` if it did not fail.
    pub(crate) fn retry_merge_now(&self, workforce: WorkforceId, item: TaskId) -> Option<CommitId> {
        let mut workforces = self.workforces();
        let failed = workforces
            .get_mut(&workforce)?
            .cannot_merge
            .get_mut(&item)?;
        failed.retry_ms = wf_store::now_ms();
        Some(failed.commit)
    }

    /// When the approved work of `item` at `commit` in `workforce`, which could not be merged, is
    /// tried again; `None` if it did not fail.
    pub(crate) fn merge_retry_ms(
        &self,
        workforce: WorkforceId,
        item: TaskId,
        commit: CommitId,
    ) -> Option<u64> {
        self.workforces()
            .get(&workforce)?
            .cannot_merge
            .get(&item)
            .filter(|failed| failed.commit == commit)
            .map(|failed| failed.retry_ms)
    }

    /// Forgets the merges of `workforce` that failed, but for those `waiting` says still wait to
    /// be merged: one that merged, went back to work or waits on a blocker is not held up by
    /// this device any more.
    pub(crate) fn retain_cannot_merge(
        &self,
        workforce: WorkforceId,
        waiting: impl Fn(TaskId, CommitId) -> bool,
    ) {
        if let Some(faults) = self.workforces().get_mut(&workforce) {
            faults.cannot_merge.retain(|item, failed| {
                let keep = waiting(*item, failed.commit);
                if !keep {
                    tracing::info!("#{} no longer waits to be merged here", item.short());
                }
                keep
            });
        }
    }

    /// Forgets that the work of `item` in `workforce` could not be merged: it merged, or goes on
    /// at the origin.
    pub(crate) fn merged(&self, workforce: WorkforceId, item: TaskId) {
        if self.of_workforce(workforce, |faults| faults.cannot_merge.remove(&item)) {
            tracing::info!("#{} goes on after all", item.short());
        }
    }

    /// Remembers whether the machine config could be read, as `what` says when it could not.
    /// Logged when it starts, changes and clears, and not in between.
    pub(crate) fn note_config_read(&self, unreadable: Option<String>) {
        let mut faults = self.lock();
        match (&faults.config, unreadable) {
            (
                Some(ConfigAtFault {
                    fault: ConfigFault::Unreadable { what: known },
                    ..
                }),
                Some(what),
            ) if *known == what => {}
            (known, Some(what)) => {
                tracing::warn!("the machine config cannot be read; no agent starts: {what}");
                let since_ms = match known {
                    // Still broken, in another way: since the first.
                    Some(ConfigAtFault {
                        fault: ConfigFault::Unreadable { .. },
                        since_ms,
                    }) => *since_ms,
                    Some(ConfigAtFault {
                        fault: ConfigFault::NoSandbox(_),
                        ..
                    })
                    | None => wf_store::now_ms(),
                };
                faults.config = Some(ConfigAtFault {
                    fault: ConfigFault::Unreadable { what },
                    since_ms,
                });
            }
            (
                Some(ConfigAtFault {
                    fault: ConfigFault::Unreadable { .. },
                    ..
                }),
                None,
            ) => {
                tracing::info!("the machine config can be read again");
                faults.config = None;
            }
            (
                Some(ConfigAtFault {
                    fault: ConfigFault::NoSandbox(_),
                    ..
                })
                | None,
                None,
            ) => {}
        }
    }

    /// Remembers what keeps the agents of `workforce` that are to run here from being confined, as
    /// the config that was read says to. What a config that cannot be read says stays, and so does
    /// the fault of another workforce.
    pub(crate) fn note_sandbox(&self, workforce: WorkforceId, fault: Option<SandboxFault>) {
        let mut without_sandbox = self
            .without_sandbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match fault {
            Some(fault) => without_sandbox.insert(workforce, fault),
            None => without_sandbox.remove(&workforce),
        };
        let fault = without_sandbox.values().next().cloned();
        let mut faults = self.lock();
        let since_ms = match &faults.config {
            Some(ConfigAtFault {
                fault: ConfigFault::Unreadable { .. },
                ..
            }) => return,
            Some(ConfigAtFault {
                fault: ConfigFault::NoSandbox(known),
                since_ms,
            }) => {
                if fault.as_ref() == Some(known) {
                    return;
                }
                // Still wrong, in another way: since the first.
                Some(*since_ms)
            }
            None => None,
        };
        match &fault {
            Some(fault) => tracing::warn!("no agent starts: {fault}"),
            None if since_ms.is_some() => tracing::info!("agents can run in their sandbox again"),
            None => {}
        }
        faults.config = fault.map(|fault| ConfigAtFault {
            fault: ConfigFault::NoSandbox(fault),
            since_ms: since_ms.unwrap_or_else(wf_store::now_ms),
        });
    }

    /// Whether the machine config keeps agents from starting and sessions from resuming.
    pub(crate) fn config_holds(&self) -> bool {
        self.lock().config.is_some()
    }

    /// Forgets what was wrong with `harness`: it has answered a turn.
    pub(crate) fn harness_answered(&self, harness: &HarnessName) {
        if self.lock().harnesses.remove(harness).is_some() {
            tracing::info!("{harness} answers again");
        }
    }

    /// The fault that keeps any session from going on: a full disk.
    pub(crate) fn blocking_all(&self) -> Option<MachineFault> {
        self.lock()
            .out_of_space
            .as_ref()
            .map(|_| MachineFault::NoSpace)
    }

    /// Whether an agent of `harness` is to wait before it is started: while the disk is full or
    /// the machine config keeps agents from starting, for as long as no command is known for the
    /// harness, and until its retry time after a session of
    /// the harness failed for another fault of it.
    pub(crate) fn holds(&self, harness: &HarnessName, now_ms: u64) -> bool {
        let faults = self.lock();
        faults.out_of_space.is_some()
            || faults.config.is_some()
            || faults
                .harnesses
                .get(harness)
                .is_some_and(|at_fault| match at_fault.retry {
                    Retry::Never => true,
                    Retry::At(at_ms) => now_ms < at_ms,
                })
    }

    pub(crate) fn current(&self) -> MachineFaults {
        self.lock().clone()
    }

    /// What is wrong with this machine now, as `workforce` sees it.
    pub(crate) fn current_in(&self, workforce: WorkforceId) -> MachineFaults {
        let of_workforce = self
            .workforces()
            .get(&workforce)
            .cloned()
            .unwrap_or_default();
        let mut faults = MachineFaults {
            origin_unreachable: of_workforce.origin_unreachable,
            forge_unusable: of_workforce.forge_unusable,
            cannot_merge: of_workforce.cannot_merge.into_values().collect(),
            no_git_identity: of_workforce.no_git_identity,
            ..self.current()
        };
        for target in of_workforce.targets.into_values() {
            faults.unrelated_targets.extend(target.unrelated);
            faults.missing_targets.extend(target.missing);
            faults.rewritten_origins.extend(target.rewritten_origin);
            faults
                .pushes_not_on_origin
                .extend(target.push_not_on_origin);
        }
        faults
    }

    /// Forgets that the disk is full once a probe write in `directory`, the data directory,
    /// succeeds and no disk that checks write to is full.
    pub(crate) fn check_space(&self, directory: &Path) {
        if self.lock().out_of_space.is_none() {
            return;
        }
        let probe = directory.join(PROBE_FILE);
        let written = std::fs::write(&probe, vec![0u8; PROBE_BYTES]);
        let _ = std::fs::remove_file(&probe);
        if written.is_ok() && self.full_disk(directory).is_none() {
            tracing::info!("there is space on the disk again");
            self.lock().out_of_space = None;
            self.space_back.notify_waiters();
        }
    }

    fn workforces(&self) -> std::sync::MutexGuard<'_, BTreeMap<WorkforceId, WorkforceFaults>> {
        self.workforces
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Takes one fault of `workforce` with `take`; whether there was one.
    fn of_workforce<T>(
        &self,
        workforce: WorkforceId,
        take: impl FnOnce(&mut WorkforceFaults) -> Option<T>,
    ) -> bool {
        self.workforces()
            .get_mut(&workforce)
            .and_then(take)
            .is_some()
    }

    /// Takes one fault of `target` of `workforce` with `take`; whether there was one.
    fn of_target<T>(
        &self,
        workforce: WorkforceId,
        target: &BranchName,
        take: impl FnOnce(&mut TargetFaults) -> Option<T>,
    ) -> bool {
        self.of_workforce(workforce, |faults| {
            faults.targets.get_mut(target).and_then(take)
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MachineFaults> {
        self.machine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// What is known to be wrong with `target` of `workforce`, to add to.
fn target_faults<'a>(
    workforces: &'a mut BTreeMap<WorkforceId, WorkforceFaults>,
    workforce: WorkforceId,
    target: &BranchName,
) -> &'a mut TargetFaults {
    let faults = workforces.entry(workforce).or_default();
    faults.targets.entry(target.clone()).or_default()
}

/// Whether `error`, or an error it comes from, says the disk is full. Git only says so in its
/// output, so the message is read as well.
pub(crate) fn is_out_of_space(error: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(error), |error| (*error).source()).any(|error| {
        let full = error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
            )
        });
        full || error.to_string().contains("No space left on device")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("writing the log failed")]
    struct Wrapped(#[source] std::io::Error);

    #[derive(Clone, Default)]
    struct Logged(std::sync::Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Logged {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_unrelated_target_is_logged_once_for_each_branch_and_tip_and_kept_per_workforce() {
        let commit = |byte: u8| -> CommitId {
            let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
            CommitId::Git(text.parse().unwrap())
        };
        let workforce = |bytes: &[u8]| WorkforceId::from(wf_core::id::EventId::of(bytes));
        let (one, other) = (workforce(b"one"), workforce(b"other"));
        let main = wf_core::testing::main_branch();
        let faults = Faults::default();
        let logged = Logged::default();
        let writer = logged.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            faults.note_unrelated_target(one, &main, commit(1), commit(2));
            faults.note_unrelated_target(one, &main, commit(1), commit(2));
            assert_eq!(
                faults
                    .current_in(one)
                    .unrelated_targets
                    .iter()
                    .map(|found| found.branch)
                    .collect::<Vec<_>>(),
                [commit(1)]
            );
            assert!(faults.current_in(other).unrelated_targets.is_empty());
            faults.note_unrelated_target(one, &main, commit(3), commit(2));
            faults.target_followed(one, &main);
            faults.note_unrelated_target(one, &main, commit(3), commit(2));
        });
        let logged = String::from_utf8(logged.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            logged.matches("has no history in common").count(),
            3,
            "{logged}"
        );
        let first = format!("main is at {}", commit(1));
        assert_eq!(logged.matches(&first).count(), 1, "{logged}");
    }

    #[test]
    fn a_full_disk_is_remembered_once_until_there_is_space() {
        let directory = tempfile::tempdir().unwrap();
        let faults = Faults::default();
        assert!(!faults.note_space("a transcript", &std::io::Error::other("permission denied")));
        assert_eq!(
            faults.current(),
            MachineFaults::default(),
            "other failures are not remembered"
        );

        assert!(faults.note_space(
            "the log",
            &Wrapped(std::io::Error::from(std::io::ErrorKind::StorageFull)),
        ));
        let first = faults
            .current()
            .out_of_space
            .expect("a full disk is remembered");
        assert!(
            first
                .what
                .starts_with("could not write the log: writing the log failed")
        );
        faults.note_space(
            "an agent repository",
            &std::io::Error::other("fatal: Unable to create 'x.lock': No space left on device"),
        );
        assert_eq!(
            faults.current().out_of_space,
            Some(first),
            "the first failure is kept"
        );
        assert_eq!(faults.blocking_all(), Some(MachineFault::NoSpace));

        faults.check_space(&directory.path().join("missing"));
        assert!(
            faults.current().out_of_space.is_some(),
            "a probe that fails keeps it"
        );
        faults.measure_disks_as_full(true);
        faults.check_space(directory.path());
        assert!(
            faults.current().out_of_space.is_some(),
            "a small write that succeeds on a disk that is still full keeps it"
        );
        faults.measure_disks_as_full(false);
        faults.check_space(directory.path());
        assert!(faults.current().is_empty());
        assert!(!directory.path().join(PROBE_FILE).exists());
    }

    #[test]
    fn the_machine_config_holds_every_agent_until_it_is_read_and_its_sandbox_works() {
        let faults = Faults::default();
        let workforce = WorkforceId::from(wf_core::id::EventId::of(b"one"));
        let claude = HarnessName::new("claude-code").unwrap();
        let held = |faults: &Faults| faults.config_holds() && faults.holds(&claude, 0);

        faults.note_config_read(Some("config.toml:3: unknown field `x`".to_string()));
        let first = faults.current().config.unwrap();
        assert!(held(&faults));
        faults.note_sandbox(workforce, None);
        assert!(held(&faults), "a config that cannot be read stays");
        faults.note_config_read(Some("config.toml:4: unknown field `y`".to_string()));
        let second = faults.current().config.unwrap();
        assert_eq!(second.since_ms, first.since_ms, "broken since the first");
        assert_eq!(
            second.fault,
            ConfigFault::Unreadable {
                what: "config.toml:4: unknown field `y`".to_string()
            }
        );

        faults.note_config_read(None);
        assert!(!held(&faults));
        faults.note_sandbox(workforce, Some(SandboxFault::NotSetUp));
        assert_eq!(
            faults.current().config.unwrap().fault,
            ConfigFault::NoSandbox(SandboxFault::NotSetUp)
        );
        faults.note_config_read(None);
        assert!(
            held(&faults),
            "a config that is read keeps the missing sandbox"
        );
        faults.note_sandbox(workforce, None);
        assert!(faults.current().is_empty());
    }

    #[test]
    fn a_missing_sandbox_stays_at_fault_while_another_workforce_still_has_agents_to_run_in_it() {
        let faults = Faults::default();
        let (first, second) = (
            WorkforceId::from(wf_core::id::EventId::of(b"one")),
            WorkforceId::from(wf_core::id::EventId::of(b"two")),
        );
        faults.note_sandbox(first, Some(SandboxFault::NotSetUp));
        let at_fault = faults.current().config;
        assert!(at_fault.is_some());
        faults.note_sandbox(second, None);
        assert_eq!(faults.current().config, at_fault);
        faults.note_sandbox(first, None);
        assert!(faults.current().is_empty());
    }

    #[test]
    fn an_unknown_harness_is_held_until_a_command_is_known() {
        let faults = Faults::default();
        let typo = HarnessName::new("claud-code").unwrap();
        let betty = AgentName::new("betty").unwrap();
        let unknown = BTreeMap::from([(typo.clone(), vec![betty])]);
        let workforce = WorkforceId::from(wf_core::id::EventId::of(b"one"));
        faults.sync_unknown_harnesses(workforce, unknown.clone());
        let first = faults.current().harnesses[&typo].clone();
        assert_eq!(first.fault, HarnessFault::Unknown);
        assert_eq!(first.what, "used by betty");
        faults.sync_unknown_harnesses(workforce, unknown);
        assert_eq!(faults.current().harnesses[&typo].since_ms, first.since_ms);
        assert!(faults.holds(&typo, first.last_ms + 10 * RETRY_HARNESS.as_millis() as u64));

        faults.sync_unknown_harnesses(workforce, BTreeMap::new());
        assert!(faults.current().is_empty());
    }

    #[test]
    fn an_unknown_harness_stays_at_fault_while_another_workforce_still_uses_it() {
        let faults = Faults::default();
        let typo = HarnessName::new("claud-code").unwrap();
        let (first, second) = (
            WorkforceId::from(wf_core::id::EventId::of(b"one")),
            WorkforceId::from(wf_core::id::EventId::of(b"two")),
        );
        let used_by =
            |name: &str| BTreeMap::from([(typo.clone(), vec![AgentName::new(name).unwrap()])]);
        faults.sync_unknown_harnesses(first, used_by("betty"));
        let since_ms = faults.current().harnesses[&typo].since_ms;
        faults.sync_unknown_harnesses(second, used_by("carl"));
        faults.sync_unknown_harnesses(first, used_by("betty"));
        faults.sync_unknown_harnesses(second, used_by("carl"));
        let at_fault = faults.current().harnesses[&typo].clone();
        assert_eq!(
            at_fault.since_ms, since_ms,
            "one workforce's pass does not reset it"
        );
        assert_eq!(at_fault.what, "used by betty, carl");

        faults.sync_unknown_harnesses(first, BTreeMap::new());
        assert_eq!(faults.current().harnesses[&typo].what, "used by carl");
        faults.sync_unknown_harnesses(second, BTreeMap::new());
        assert!(faults.current().is_empty());
    }

    #[test]
    fn a_harness_at_fault_is_announced_once_and_held_until_it_is_tried_again() {
        let faults = Faults::default();
        let claude = HarnessName::new("claude-code").unwrap();
        let codex = HarnessName::new("codex").unwrap();
        faults.note_harness(
            &claude,
            HarnessFault::LoginLapsed,
            "Authentication required".to_string(),
            None,
        );
        let first = faults.current().harnesses[&claude].clone();
        faults.note_harness(
            &claude,
            HarnessFault::LoginLapsed,
            "again".to_string(),
            None,
        );
        let again = faults.current().harnesses[&claude].clone();
        assert_eq!(
            (again.since_ms, again.what.as_str()),
            (first.since_ms, "Authentication required"),
            "the fault is announced once, since it first happened"
        );

        let retry_ms = RETRY_HARNESS.as_millis() as u64;
        assert!(faults.holds(&claude, again.last_ms + retry_ms - 1));
        assert!(
            !faults.holds(&claude, again.last_ms + retry_ms),
            "tried again"
        );
        assert!(!faults.holds(&codex, again.last_ms), "other harnesses run");
        assert_eq!(faults.blocking_all(), None);

        faults.harness_answered(&claude);
        assert!(faults.current().is_empty());
    }

    #[test]
    fn a_usage_limit_holds_the_harness_until_the_reset() {
        let faults = Faults::default();
        let claude = HarnessName::new("claude-code").unwrap();
        let reset_ms = wf_store::now_ms() + 3 * RETRY_HARNESS.as_millis() as u64;
        faults.note_harness(
            &claude,
            HarnessFault::UsageLimit,
            "session limit".to_string(),
            Some(reset_ms),
        );
        assert_eq!(
            faults.current().harnesses[&claude].retry,
            Retry::At(reset_ms)
        );
        assert!(faults.holds(&claude, reset_ms - 1));
        assert!(!faults.holds(&claude, reset_ms));
    }

    #[test]
    fn a_merge_that_fails_waits_twice_as_long_each_time_up_to_the_most_and_a_new_commit_starts_over()
     {
        let faults = Faults::default();
        let workforce = WorkforceId::from_bytes([1; 32]);
        let item = TaskId::from_bytes([2; 32]);
        let (commit, next) = (
            CommitId::Git(wf_core::session::GitOid::from_bytes([3; 20])),
            CommitId::Git(wf_core::session::GitOid::from_bytes([4; 20])),
        );
        let first_wait = Duration::from_secs(60);
        let waits_after = |commit: CommitId| {
            let before = wf_store::now_ms();
            faults.note_cannot_merge(workforce, item, commit, "locked".into(), first_wait);
            let after = wf_store::now_ms();
            let retry_ms = faults.merge_retry_ms(workforce, item, commit).unwrap();
            let wait = |at: u64| Duration::from_millis(retry_ms - at);
            (wait(after), wait(before))
        };
        for doubled in [1, 2, 4, 8] {
            let (at_least, at_most) = waits_after(commit);
            assert!(at_least <= first_wait * doubled && first_wait * doubled <= at_most);
        }
        // 16 minutes would be more than the most.
        let (at_least, at_most) = waits_after(commit);
        assert!(at_least <= MERGE_RETRY_MAX && MERGE_RETRY_MAX <= at_most);
        assert_eq!(faults.current_in(workforce).cannot_merge[0].failures, 5);

        let (at_least, at_most) = waits_after(next);
        assert!(at_least <= first_wait && first_wait <= at_most);
        assert_eq!(faults.merge_retry_ms(workforce, item, commit), None);

        faults.retain_cannot_merge(workforce, |_, waiting| waiting == next);
        assert_eq!(faults.current_in(workforce).cannot_merge.len(), 1);
        faults.merged(workforce, item);
        assert!(faults.current_in(workforce).cannot_merge.is_empty());
    }
}
