//! Tells the principal of the device when something new waits on them, with the command under
//! `[notify]` in the machine config: once for each new entry of their inbox, both what the state
//! says and what only the daemon knows. Permission requests are told of where they are held.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use wf_core::id::{EventId, TaskId, WorkforceId};
use wf_core::identity::DeviceKey;
use wf_core::inbox::{InboxEntry, InboxKind};
use wf_core::lifecycle::OriginWait;
use wf_core::name::HarnessName;
use wf_core::policy::BranchName;
use wf_core::session::{CommitId, HarnessFault};
use wf_core::state::State;

use crate::faults::{ConfigFault, MachineFaults};
use crate::kept::{self, FaultNotice};
use crate::machine_config::{Notice, NotifyConfig};
use crate::runner::MergeProgress;
use crate::{Daemon, Loaded};

/// The file in the directory of a workforce with what the principal was told of, so that a
/// restart does not tell of it again.
const ANNOUNCED_FILE: &str = "announced.json";

/// A notify command that takes longer is stopped.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);

/// How long the origin or its forge cannot be reached before the principal is told of it: both
/// are tried again every minute, and a short network drop is not worth a notification.
const NETWORK_DROP: Duration = Duration::from_secs(5 * 60);

/// How long the target of a task is missing before the principal is told of it: until then it may
/// be on its way from the device or the origin that has it.
const TARGET_ON_ITS_WAY: Duration = Duration::from_secs(60);

/// How long after a start of the daemon a fault told of before it counts as still there while it
/// is not found again: the daemon keeps faults in memory only, and finds most of them again only
/// when it next tries what failed. Longer than [`crate::RETRY_HARNESS`] and
/// [`crate::MERGE_RETRY_MAX`].
const FOUND_AGAIN_WITHIN: Duration = Duration::from_secs(15 * 60);

/// Something the principal was told of, as [`ANNOUNCED_FILE`] keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Announced {
    Inbox(InboxEntry),
    Kept(Kept),
}

/// Something only the daemon knows that waits on the principal, by what makes it new: another
/// commit or another harness is told of again, another error or a later try is not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kept {
    Machine(MachineWide),
    NoGitIdentity {
        key: String,
    },
    OriginUnreachable,
    ForgeUnusable,
    MissingTarget {
        target: BranchName,
    },
    UnrelatedTarget {
        branch: CommitId,
        tip: CommitId,
    },
    RewrittenOrigin {
        origin: CommitId,
        tip: CommitId,
    },
    PushNotOnOrigin {
        commit: CommitId,
    },
    LostPush {
        push: EventId,
    },
    CannotMerge {
        item: TaskId,
        commit: CommitId,
    },
    AtOrigin {
        item: TaskId,
        url: String,
        waits_for: OriginWait,
    },
}

/// A fault of the machine itself, which the daemon knows of in every workforce.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MachineWide {
    OutOfSpace,
    ConfigUnreadable,
    NoSandbox,
    Harness {
        harness: HarnessName,
        fault: HarnessFault,
    },
}

/// Something that waits on the principal now, and how a notification tells of it.
struct Waits {
    what: Announced,
    /// When a fault began, in milliseconds since the Unix epoch.
    since_ms: Option<u64>,
    notice: Notice,
}

impl Waits {
    fn fault(what: Kept, (title, fault): (String, FaultNotice)) -> Self {
        Self {
            what: Announced::Kept(what),
            since_ms: Some(fault.since_ms),
            notice: fault.entry(title),
        }
    }

    fn kept(what: Kept, notice: Notice) -> Self {
        Self {
            what: Announced::Kept(what),
            since_ms: None,
            notice,
        }
    }

    /// Whether it is worth telling of at `now_ms`.
    fn is_due(&self, now_ms: u64) -> bool {
        match (&self.what, self.since_ms) {
            (Announced::Kept(Kept::OriginUnreachable | Kept::ForgeUnusable), Some(since_ms)) => {
                now_ms >= since_ms.saturating_add(millis(NETWORK_DROP))
            }
            (Announced::Kept(Kept::MissingTarget { .. }), Some(since_ms)) => {
                now_ms >= since_ms.saturating_add(millis(TARGET_ON_ITS_WAY))
            }
            (Announced::Inbox(_) | Announced::Kept(_), _) => true,
        }
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What waits on the principal of `own`, oldest first, then what only the daemon knows.
fn waiting(
    state: &State,
    own: DeviceKey,
    faults: MachineFaults,
    merges: &[MergeProgress],
) -> Vec<Waits> {
    let principal = state.principal_of(&own);
    let inbox = principal.map_or_else(Vec::new, |principal| state.inbox(principal));
    let mut waiting: Vec<Waits> = inbox
        .into_iter()
        .rev()
        .map(|entry| Waits {
            notice: Notice {
                kind: entry.waiting.kind(),
                item: Some(entry.item),
                title: state.inbox_title(entry.item),
                what: state.what_waits(&entry),
            },
            what: Announced::Inbox(entry),
            since_ms: None,
        })
        .collect();
    let lost = principal.map_or_else(Vec::new, |principal| state.lost_pushes(principal));
    waiting.extend(lost.iter().map(|push| {
        let what = Kept::LostPush { push: push.event() };
        Waits::kept(what, kept::lost_push_notice(state, push))
    }));
    waiting.extend(kept::waiting_at_origin(state, merges).into_iter().map(
        |(item, pull_request)| {
            let notice = Notice {
                kind: InboxKind::AtOrigin,
                item: Some(item.into()),
                title: state.inbox_title(item.into()),
                what: pull_request.what_waits(),
            };
            let what = Kept::AtOrigin {
                item,
                url: pull_request.url,
                waits_for: pull_request.waits_for,
            };
            Waits::kept(what, notice)
        },
    ));
    waiting.extend(faults_waiting(state, faults));
    waiting
}

/// Takes `faults` apart, so that a new kind of fault does not compile until it is told of.
fn faults_waiting(state: &State, faults: MachineFaults) -> Vec<Waits> {
    let MachineFaults {
        out_of_space,
        harnesses,
        unrelated_targets,
        missing_targets,
        origin_unreachable,
        rewritten_origins,
        forge_unusable,
        pushes_not_on_origin,
        cannot_merge,
        config,
        no_git_identity,
    } = faults;
    let mut waiting = Vec::new();
    waiting.extend(out_of_space.map(|full| {
        let what = Kept::Machine(MachineWide::OutOfSpace);
        Waits::fault(what, kept::out_of_space_notice(&full))
    }));
    waiting.extend(config.map(|at_fault| {
        let what = match &at_fault.fault {
            ConfigFault::Unreadable { .. } => MachineWide::ConfigUnreadable,
            ConfigFault::NoSandbox(_) => MachineWide::NoSandbox,
        };
        Waits::fault(Kept::Machine(what), kept::config_notice(&at_fault))
    }));
    waiting.extend(no_git_identity.map(|missing| {
        let notice = kept::no_git_identity_notice(&missing);
        Waits::fault(Kept::NoGitIdentity { key: missing.key }, notice)
    }));
    waiting.extend(harnesses.iter().map(|(harness, at_fault)| {
        let what = MachineWide::Harness {
            harness: harness.clone(),
            fault: at_fault.fault,
        };
        let notice = kept::harness_notice(harness, at_fault);
        Waits::fault(Kept::Machine(what), notice)
    }));
    waiting.extend(origin_unreachable.map(|unreachable| {
        let notice = kept::origin_unreachable_notice(&unreachable);
        Waits::fault(Kept::OriginUnreachable, notice)
    }));
    waiting.extend(forge_unusable.map(|unusable| {
        let notice = kept::forge_unusable_notice(&unusable);
        Waits::fault(Kept::ForgeUnusable, notice)
    }));
    waiting.extend(missing_targets.iter().map(|missing| {
        let what = Kept::MissingTarget {
            target: missing.target.clone(),
        };
        Waits {
            since_ms: Some(missing.since_ms),
            ..Waits::kept(what, kept::missing_target_notice(state, missing))
        }
    }));
    waiting.extend(unrelated_targets.iter().map(|unrelated| {
        let what = Kept::UnrelatedTarget {
            branch: unrelated.branch,
            tip: unrelated.tip,
        };
        Waits::kept(what, kept::unrelated_target_notice(state, unrelated))
    }));
    waiting.extend(rewritten_origins.iter().map(|rewritten| {
        let what = Kept::RewrittenOrigin {
            origin: rewritten.origin,
            tip: rewritten.tip,
        };
        Waits::kept(what, kept::rewritten_origin_notice(state, rewritten))
    }));
    waiting.extend(pushes_not_on_origin.iter().map(|push| {
        let what = Kept::PushNotOnOrigin {
            commit: push.commit,
        };
        Waits::kept(what, kept::push_not_on_origin_notice(push))
    }));
    waiting.extend(cannot_merge.iter().map(|failed| {
        let what = Kept::CannotMerge {
            item: failed.item,
            commit: failed.commit,
        };
        Waits::kept(what, kept::cannot_merge_notice(state, failed, &[]))
    }));
    waiting
}

/// What the notifications of all workforces of the daemon share.
#[derive(Default)]
pub(crate) struct Notifications {
    /// `[notify]` of the machine config that was last read, for while it cannot be read.
    last_config: Mutex<Option<NotifyConfig>>,
    /// Since when each fault of the machine itself was there that a workforce told of last, so
    /// that the others do not tell of it as well.
    machine_wide: Mutex<BTreeMap<MachineWide, u64>>,
}

impl Notifications {
    pub(crate) fn config_read(&self, config: &NotifyConfig) {
        *lock(&self.last_config) = Some(config.clone());
    }

    /// `[notify]` as it was last read; `None` if this daemon never read a machine config.
    pub(crate) fn last_config(&self) -> Option<NotifyConfig> {
        lock(&self.last_config).clone()
    }

    /// Whether the workforce that asks is the one to tell of `waits`, and not another one that
    /// did.
    fn is_first(&self, waits: &Waits) -> bool {
        match (&waits.what, waits.since_ms) {
            (Announced::Kept(Kept::Machine(fault)), Some(since_ms)) => {
                lock(&self.machine_wide).insert(fault.clone(), since_ms) != Some(since_ms)
            }
            (Announced::Inbox(_) | Announced::Kept(_), _) => true,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Tells the principal of what is new among what waits on them in one workforce. The dispatcher
/// runs it after each of its turns, so that work it is about to merge or finish is not told of.
pub(crate) struct Notifier {
    path: PathBuf,
    /// What was told of, kept in memory so that a file that cannot be written does not make
    /// everything be told of again.
    announced: Vec<Announced>,
    /// Of `announced`, what the daemon knew before it started and has not found again yet. Counts
    /// as still waiting until `found_again_until_ms`.
    not_found_again: Vec<Announced>,
    found_again_until_ms: u64,
    /// What was wrong with the machine config when it could not be told of, so it is logged once.
    untold_config: Option<String>,
}

impl Notifier {
    /// Reads what was told of from the directory of the workforce, as the daemon starts on it at
    /// `now_ms`.
    pub(crate) fn load(workforce_directory: &Path, now_ms: u64) -> Self {
        let path = workforce_directory.join(ANNOUNCED_FILE);
        let announced = load(&path);
        let not_found_again = announced
            .iter()
            .filter(|announced| match announced {
                // Known as soon as the log and the config are read.
                Announced::Inbox(_)
                | Announced::Kept(
                    Kept::LostPush { .. }
                    | Kept::NoGitIdentity { .. }
                    | Kept::Machine(MachineWide::ConfigUnreadable | MachineWide::NoSandbox),
                ) => false,
                Announced::Kept(
                    Kept::Machine(MachineWide::OutOfSpace | MachineWide::Harness { .. })
                    | Kept::OriginUnreachable
                    | Kept::ForgeUnusable
                    | Kept::MissingTarget { .. }
                    | Kept::UnrelatedTarget { .. }
                    | Kept::RewrittenOrigin { .. }
                    | Kept::PushNotOnOrigin { .. }
                    | Kept::CannotMerge { .. }
                    | Kept::AtOrigin { .. },
                ) => true,
            })
            .cloned()
            .collect();
        Notifier {
            path,
            announced,
            not_found_again,
            found_again_until_ms: now_ms.saturating_add(millis(FOUND_AGAIN_WITHIN)),
            untold_config: None,
        }
    }

    /// Tells of what waits on the principal of the device in `workforce` and was not told of yet.
    pub(crate) async fn announce(
        &mut self,
        daemon: &Daemon,
        workforce: WorkforceId,
        loaded: &Loaded,
    ) {
        let Some(notify) = self.notify_config(daemon) else {
            return;
        };
        if notify.command.is_none() {
            return;
        }
        let own = daemon.device();
        let faults = daemon.faults.current_in(workforce);
        let merges = loaded.pull_requests.progress();
        let Ok(waiting) = daemon
            .read(loaded, move |state| waiting(state, own, faults, &merges))
            .await
        else {
            return;
        };
        for new in self.take_new(waiting, wf_store::now_ms()) {
            if daemon.notifications.is_first(&new) {
                run_command(&notify, &new.notice);
            }
        }
    }

    /// `[notify]` of the machine config, or as it was last read while the config cannot be read.
    fn notify_config(&mut self, daemon: &Daemon) -> Option<NotifyConfig> {
        let error = match daemon.machine_config() {
            Ok(config) => {
                self.untold_config = None;
                return Some(config.notify);
            }
            Err(error) => crate::explain(&error),
        };
        let last = daemon.notifications.last_config();
        if last.is_none() && self.untold_config.as_ref() != Some(&error) {
            tracing::warn!(
                "the principal cannot be told of what waits on them, as no notify command was \
                 read since the daemon started: {error}"
            );
            self.untold_config = Some(error);
        }
        last
    }

    /// What of `waiting` was not told of yet and is due at `now_ms`, which counts as told of from
    /// then on. Forgets what no longer waits: what comes back to wait is told of again.
    fn take_new(&mut self, waiting: Vec<Waits>, now_ms: u64) -> Vec<Waits> {
        let waits = |announced: &Announced| waiting.iter().any(|waits| waits.what == *announced);
        if now_ms >= self.found_again_until_ms {
            self.not_found_again.clear();
        }
        self.not_found_again.retain(|announced| !waits(announced));
        let told_before = self.announced.len();
        self.announced
            .retain(|announced| waits(announced) || self.not_found_again.contains(announced));
        let forgot = self.announced.len() < told_before;
        let new: Vec<Waits> = waiting
            .into_iter()
            .filter(|waits| waits.is_due(now_ms) && !self.announced.contains(&waits.what))
            .collect();
        if new.is_empty() && !forgot {
            return new;
        }
        self.announced
            .extend(new.iter().map(|waits| waits.what.clone()));
        if let Err(error) = save(&self.path, &self.announced) {
            tracing::warn!(
                "{}: {error}; after a restart, what waits may be told of again",
                self.path.display()
            );
        }
        new
    }
}

/// What was told of; nothing if the file is missing or unreadable.
fn load(path: &Path) -> Vec<Announced> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!("{}: {error}", path.display());
            return Vec::new();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        tracing::warn!("{}: {error}", path.display());
        Vec::new()
    })
}

/// Replaces the file in one step, so a crash leaves the old list or the new one.
fn save(path: &Path, announced: &[Announced]) -> std::io::Result<()> {
    let text = serde_json::to_string(announced).map_err(std::io::Error::other)?;
    crate::data_dir::write_private(path, text.as_bytes())
}

/// Runs the notify command for `notice` in the background, without a shell. A command that fails
/// is logged and nothing waits for it.
pub(crate) fn run_command(config: &NotifyConfig, notice: &Notice) {
    let Some(command) = config.command_for(notice) else {
        return;
    };
    crate::spawn(async move {
        let Some((program, arguments)) = command.split_first() else {
            return;
        };
        let mut command = tokio::process::Command::new(program);
        command.args(arguments).kill_on_drop(true);
        crate::inherit::only_stdio(&mut command);
        let output = command.output();
        match tokio::time::timeout(COMMAND_TIMEOUT, output).await {
            Ok(Ok(output)) if output.status.success() => {}
            Ok(Ok(output)) => tracing::warn!(
                "the notify command `{program}` failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Ok(Err(error)) => {
                tracing::warn!("could not run the notify command `{program}`: {error}")
            }
            Err(_) => tracing::warn!(
                "the notify command `{program}` did not finish within {}s and was stopped",
                COMMAND_TIMEOUT.as_secs()
            ),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use wf_core::id::{CommentId, ItemId};
    use wf_core::inbox::Waiting;

    use crate::faults::{HarnessAtFault, OriginUnreachable, OutOfSpace, Retry};

    const MINUTE_MS: u64 = 60_000;

    fn blocker(byte: u8) -> Waits {
        let entry = InboxEntry {
            item: ItemId::from_bytes([byte; 32]),
            waiting: Waiting::Blocker {
                comment: CommentId::from_bytes([byte; 32]),
            },
        };
        Waits {
            notice: Notice {
                kind: InboxKind::Blocker,
                item: Some(entry.item),
                title: format!("blocker {byte}"),
                what: String::new(),
            },
            what: Announced::Inbox(entry),
            since_ms: None,
        }
    }

    fn of(faults: MachineFaults) -> Vec<Waits> {
        faults_waiting(&State::default(), faults)
    }

    fn full_disk(since_ms: u64) -> Vec<Waits> {
        of(MachineFaults {
            out_of_space: Some(OutOfSpace {
                since_ms,
                what: "the log".to_string(),
            }),
            ..MachineFaults::default()
        })
    }

    fn told(notifier: &mut Notifier, waiting: Vec<Waits>, now_ms: u64) -> Vec<String> {
        notifier
            .take_new(waiting, now_ms)
            .into_iter()
            .map(|waits| waits.notice.title)
            .collect()
    }

    #[test]
    fn each_entry_is_told_of_once_across_restarts() {
        let directory = tempfile::tempdir().unwrap();
        let mut notifier = Notifier::load(directory.path(), 0);
        assert_eq!(told(&mut notifier, vec![blocker(1)], 0), ["blocker 1"]);
        assert!(told(&mut notifier, vec![blocker(1)], 0).is_empty());

        let mut restarted = Notifier::load(directory.path(), 0);
        assert_eq!(
            told(&mut restarted, vec![blocker(1), blocker(2)], 0),
            ["blocker 2"]
        );
        assert!(told(&mut restarted, vec![blocker(2)], 0).is_empty());
        assert_eq!(
            told(&mut restarted, vec![blocker(1), blocker(2)], 0),
            ["blocker 1"],
            "an entry that was gone and is back is told of again"
        );
    }

    #[test]
    fn what_cannot_be_saved_is_still_told_of_once() {
        let directory = tempfile::tempdir().unwrap();
        let mut notifier = Notifier::load(&directory.path().join("missing"), 0);
        assert_eq!(told(&mut notifier, vec![blocker(1)], 0), ["blocker 1"]);
        assert!(told(&mut notifier, vec![blocker(1)], 0).is_empty());
    }

    #[test]
    fn a_fault_found_again_after_a_restart_is_not_told_of_again() {
        let directory = tempfile::tempdir().unwrap();
        let title = ["The disk is full"];
        let mut notifier = Notifier::load(directory.path(), 0);
        assert_eq!(told(&mut notifier, full_disk(0), 0), title);

        // The restarted daemon learns that the disk is full only when a write fails again.
        let mut restarted = Notifier::load(directory.path(), 0);
        assert!(told(&mut restarted, Vec::new(), MINUTE_MS).is_empty());
        assert!(told(&mut restarted, full_disk(MINUTE_MS), MINUTE_MS).is_empty());
        assert!(told(&mut restarted, Vec::new(), 2 * MINUTE_MS).is_empty());
        assert_eq!(
            told(&mut restarted, full_disk(3 * MINUTE_MS), 3 * MINUTE_MS),
            title,
            "it was gone, and is new"
        );

        let mut restarted = Notifier::load(directory.path(), 0);
        let later = millis(FOUND_AGAIN_WITHIN);
        assert!(told(&mut restarted, Vec::new(), later).is_empty());
        assert_eq!(
            told(&mut restarted, full_disk(later), later),
            title,
            "not found again for long, it was over"
        );
    }

    #[test]
    fn an_origin_that_cannot_be_reached_is_told_of_only_once_it_lasts() {
        let unreachable = |since_ms| {
            of(MachineFaults {
                origin_unreachable: Some(OriginUnreachable {
                    since_ms,
                    what: "no route to host".to_string(),
                }),
                ..MachineFaults::default()
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let mut notifier = Notifier::load(directory.path(), 0);
        assert!(told(&mut notifier, unreachable(0), MINUTE_MS).is_empty());
        assert!(told(&mut notifier, Vec::new(), 2 * MINUTE_MS).is_empty());
        let since = 3 * MINUTE_MS;
        assert!(told(&mut notifier, unreachable(since), 6 * MINUTE_MS).is_empty());
        let lasted = since + millis(NETWORK_DROP);
        assert_eq!(
            told(&mut notifier, unreachable(since), lasted),
            ["The origin cannot be reached"]
        );
        assert!(told(&mut notifier, unreachable(since), lasted + MINUTE_MS).is_empty());
    }

    #[test]
    fn a_harness_is_told_of_once_for_each_fault_however_often_it_is_tried() {
        let at_fault = |fault, last_ms| {
            let harness = HarnessAtFault {
                fault,
                since_ms: 0,
                last_ms,
                what: format!("failed at {last_ms}"),
                retry: Retry::At(last_ms + MINUTE_MS),
            };
            of(MachineFaults {
                harnesses: BTreeMap::from([(HarnessName::new("codex").unwrap(), harness)]),
                ..MachineFaults::default()
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let mut notifier = Notifier::load(directory.path(), 0);
        assert_eq!(
            told(&mut notifier, at_fault(HarnessFault::UsageLimit, 0), 0),
            ["codex hit its usage limit"]
        );
        let again = at_fault(HarnessFault::UsageLimit, MINUTE_MS);
        assert!(told(&mut notifier, again, MINUTE_MS).is_empty());
        let lapsed = at_fault(HarnessFault::LoginLapsed, MINUTE_MS);
        assert_eq!(
            told(&mut notifier, lapsed, MINUTE_MS),
            ["The login of codex has lapsed"]
        );
    }

    #[test]
    fn a_fault_of_the_machine_is_told_of_by_one_workforce_each_time_it_happens() {
        let notifications = Notifications::default();
        let is_first = |waits: Vec<Waits>| notifications.is_first(&waits[0]);
        assert!(is_first(full_disk(1)));
        assert!(!is_first(full_disk(1)), "another workforce told of it");
        assert!(is_first(full_disk(2)), "it was over, and is new");
        assert!(is_first(vec![blocker(1)]));
        assert!(is_first(vec![blocker(1)]));
    }
}
