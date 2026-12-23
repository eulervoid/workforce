//! The checks of the policy, run on the merge result in the workforce's check worktree before
//! the work is reviewed and again before the target moves.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;
use wf_core::event::{
    CheckOutcome, CheckRun, CheckStage, CheckTime, CommentKind, Commented, EventBody,
};
use wf_core::id::{CommentId, TaskId, WorkforceId};
use wf_core::identity::{Actor, PrincipalKey};
use wf_core::lifecycle::AfterFailedChecks;
use wf_core::policy::CheckConfig;
use wf_core::session::{CommitId, GitOid};
use wf_core::state::State;
use wf_vcs::GitCli;

use super::merge::{Attempt, MergeStep};
use super::{SessionError, blocking};
use crate::command::{CommandRun, CommandRunner, Confinement, Outcome};
use crate::machine_config::{CheckRunConfig, SandboxConfig};
use crate::space::{FullDisk, measured_during};
use crate::{Daemon, Loaded};

/// A check that did not pass on the merge result, and whose fault that is.
pub(super) struct FailedCheck {
    pub check: CheckConfig,
    /// The merge result.
    pub tree: GitOid,
    /// The run on the merge result.
    pub run: CommandRun,
    /// The sandbox it ran in.
    pub sandbox: SandboxConfig,
    pub blame: Blame,
}

impl FailedCheck {
    /// What failed, and what can be done about it, said to whoever is to resolve it.
    pub(super) fn told(&self, target: &str) -> String {
        let name = &self.check.name;
        let what = match self.blame {
            Blame::Work => format!("The check `{name}` fails on the merge into {target}."),
            Blame::Target => format!(
                "The check `{name}` fails on {target} itself, not only on the merge with this work. \
                 Resolve this once {target} passes it, and the merge is checked again."
            ),
            Blame::TimedOut(timeout) => format!(
                "The check `{name}` ran longer than {} on the merge into {target} and was stopped. \
                 Resolve this to check it again; the policy's timeout or the machine's \
                 `[check] max_timeout` may be too short.",
                humantime::format_duration(timeout)
            ),
        };
        let sandbox = match self.sandbox {
            SandboxConfig::Fence(_) => "Fence",
            SandboxConfig::Off {} => "none",
            SandboxConfig::External {} => "the machine's own",
        };
        format!(
            "{what}\n\nCommand: `{}`\nTree: {}\nSandbox: {sandbox}\nLog: {}\n\n```\n{}\n```",
            self.check.run.join(" "),
            self.tree,
            self.run.log.display(),
            self.run.tail
        )
    }
}

/// What `failed` say, one after the other.
pub(super) fn told_all<'a>(
    failed: impl IntoIterator<Item = &'a FailedCheck>,
    target: &str,
) -> String {
    let told: Vec<_> = failed
        .into_iter()
        .map(|failed| failed.told(target))
        .collect();
    told.join("\n\n")
}

/// Why a check did not pass on the merge result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Blame {
    /// It passes on the target's own tree: the work broke it.
    Work,
    /// It fails on the target's own tree as well.
    Target,
    /// It ran longer than it may on this machine, and was stopped.
    TimedOut(Duration),
}

/// How many logs of each check are kept: those of older runs are deleted as checks run.
const LOGS_KEPT_PER_CHECK: usize = 10;

/// How long a pass is kept. The trees checked again are those of work in review, and a pass on
/// one that is older is only run again.
const PASSES_KEPT_FOR: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// Deletes all but the last [`LOGS_KEPT_PER_CHECK`] logs of each check in `logs`, which has a
/// directory per check and a file per run whose name starts with the time it started.
fn prune_check_logs(logs: &Path) -> std::io::Result<()> {
    let checks = match std::fs::read_dir(logs) {
        Ok(checks) => checks,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for check in checks {
        let check = check?;
        if !check.file_type()?.is_dir() {
            continue;
        }
        let mut runs = std::fs::read_dir(check.path())?
            .map(|run| run.map(|run| run.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        runs.sort();
        let older = runs.len().saturating_sub(LOGS_KEPT_PER_CHECK);
        for run in &runs[..older] {
            std::fs::remove_file(run)?;
        }
    }
    Ok(())
}

/// The checks that passed on this machine, by tree, command and sandbox: one empty file each. A
/// check's result depends on nothing else, so one that passed on a tree at submission does not run
/// again at the merge.
#[derive(Clone)]
struct PassedChecks {
    directory: PathBuf,
}

impl PassedChecks {
    /// Deletes the passes older than [`PASSES_KEPT_FOR`] at `now`.
    fn prune(&self, now: SystemTime) -> std::io::Result<()> {
        let passes = match std::fs::read_dir(&self.directory) {
            Ok(passes) => passes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for pass in passes {
            let pass = pass?;
            let age = now
                .duration_since(pass.metadata()?.modified()?)
                .unwrap_or_default();
            if age > PASSES_KEPT_FOR {
                std::fs::remove_file(pass.path())?;
            }
        }
        Ok(())
    }

    fn contains(&self, tree: GitOid, check: &CheckConfig, sandbox: &SandboxConfig) -> bool {
        self.path(tree, check, sandbox).exists()
    }

    fn insert(
        &self,
        tree: GitOid,
        check: &CheckConfig,
        sandbox: &SandboxConfig,
    ) -> Result<(), SessionError> {
        let path = self.path(tree, check, sandbox);
        std::fs::create_dir_all(&self.directory)
            .and_then(|()| std::fs::write(&path, ""))
            .map_err(|source| SessionError::Io { path, source })
    }

    fn path(&self, tree: GitOid, check: &CheckConfig, sandbox: &SandboxConfig) -> PathBuf {
        let mut key = blake3::Hasher::new();
        key.update(tree.as_bytes());
        for argument in &check.run {
            // Each argument with its length, so that no two commands share a key.
            key.update(&(argument.len() as u64).to_le_bytes());
            key.update(argument.as_bytes());
        }
        // Checks always run in `[sandbox]`, but what it allows is all of its config: a pass in
        // the sandbox before it changed does not say the check passes in the changed one, so the
        // check runs again.
        key.update(&serde_json::to_vec(sandbox).expect("a sandbox config serializes"));
        self.directory.join(key.finalize().to_hex().as_str())
    }
}

/// Runs checks in the check worktree, in one sandbox.
struct Checker<'a> {
    /// Whose halt stops a check that runs.
    daemon: &'a Daemon,
    runner: CommandRunner<'a>,
    passed: PassedChecks,
    limits: &'a CheckRunConfig,
    sandbox: &'a SandboxConfig,
}

/// What came of a check on one tree.
enum Ran {
    /// It passed there before, so it did not run.
    PassedBefore,
    Passed {
        ms: u64,
    },
    /// It failed or timed out, and the disk was not full.
    NotPassed {
        run: CommandRun,
        ms: u64,
    },
}

impl Checker<'_> {
    /// Runs `check` on `tree`, unless it passed there already. One that does not pass while the
    /// disk is full is an error and a fault of the machine: what failed for that and what for the
    /// work cannot be told apart.
    async fn run(&self, check: &CheckConfig, tree: GitOid) -> Result<Ran, SessionError> {
        if self.passed.contains(tree, check, self.sandbox) {
            return Ok(Ran::PassedBefore);
        }
        let started = Instant::now();
        let data_dir = self.daemon.launch.data_dir.root();
        let running = self
            .runner
            .run(tree, &check.name, &check.run, self.limits.timeout(check));
        let (run, full_disk) = tokio::select! {
            biased;
            // Dropping the run stops what it started, before the turn at the checks is handed on.
            () = self.daemon.until_halted() => return Err(SessionError::Halted),
            measured = measured_during(running, || self.daemon.faults.full_disk(data_dir)) => measured,
        };
        let run = run?;
        let ms = millis_since(started);
        match run.outcome {
            Outcome::Passed => {
                self.passed.insert(tree, check, self.sandbox)?;
                Ok(Ran::Passed { ms })
            }
            Outcome::Failed(_) | Outcome::TimedOut => match full_disk {
                None => Ok(Ran::NotPassed { run, ms }),
                Some(FullDisk { directory, free }) => {
                    self.daemon.faults.note_full_disk(format!(
                        "the check `{}` did not pass while only {free} were free on the disk of \
                         {}; its log is {}",
                        check.name,
                        directory.display(),
                        run.log.display()
                    ));
                    Err(SessionError::DiskFullDuringCheck(check.name.clone()))
                }
            },
        }
    }
}

fn millis_since(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl Daemon {
    /// Runs every one of `checks` on `tree`, the merge of the work of `item` into the target at
    /// `base`, in order, in the sandbox of every agent, and returns those that did not pass. A
    /// check that failed runs on the target's own tree too, to tell whose fault it is. `step` is
    /// told where the run is, as a merge would say it. What the run took is written as a
    /// `CheckRun` once it ended, if any check ran. A run that the full disk made fail ends with
    /// [`SessionError::DiskFullDuringCheck`] and writes none: it is to run again.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn check_merge(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        item: TaskId,
        repository: &Path,
        checks: &[CheckConfig],
        base: CommitId,
        tree: GitOid,
        stage: CheckStage,
        step: impl Fn(MergeStep),
    ) -> Result<Vec<FailedCheck>, SessionError> {
        if checks.is_empty() {
            return Ok(Vec::new());
        }
        // One run at a time per workforce: they share the check worktree.
        let waiting = Instant::now();
        let _running = self
            .checking
            .take(workforce, stage, || {
                step(MergeStep::AwaitingChecks {
                    since_ms: wf_store::now_ms(),
                })
            })
            .await;
        let waited_ms = millis_since(waiting);
        step(MergeStep::Merging);
        let config = self.machine_config()?;
        let git = {
            let repository = repository.to_path_buf();
            blocking(move || GitCli::open(&repository)).await??
        };
        let sandbox = &config.sandbox;
        let directory = self.workforce_directory(workforce);
        let (worktree, profile_file, git_config, logs) = (
            self.launch.data_dir.check_worktree(&workforce),
            directory.join("sandbox").join("check.json"),
            directory.join("sandbox").join("check.gitconfig"),
            directory.join("check-logs"),
        );
        let passed = PassedChecks {
            directory: directory.join("checks-passed"),
        };
        {
            let (logs, passed) = (logs.clone(), passed.clone());
            let pruned = blocking(move || {
                prune_check_logs(&logs).and_then(|()| passed.prune(SystemTime::now()))
            })
            .await?;
            if let Err(error) = pruned {
                tracing::warn!("could not delete old check logs or passes: {error}");
            }
        }
        let mut environment = config.environment.clone();
        crate::command::mark_as_daemon_command(&mut environment, &self.launch.data_dir);
        let checker = Checker {
            daemon: self,
            runner: CommandRunner {
                git: &git,
                confinement: Confinement::for_checks(
                    crate::sandbox::Access {
                        directory: &worktree,
                        socket: &self.launch.socket,
                        data_dir: &self.launch.data_dir,
                        machine_config: self.launch.machine_config.as_deref(),
                        harness: None,
                    },
                    sandbox,
                    &environment,
                    &profile_file,
                    &git_config,
                ),
                logs: &logs,
            },
            passed,
            limits: &config.check,
            sandbox,
        };

        let mut times = Vec::new();
        let mut failed = Vec::new();
        for (index, check) in checks.iter().enumerate() {
            step(MergeStep::Checking {
                check: check.name.clone(),
                number: index + 1,
                of: checks.len(),
                since_ms: wf_store::now_ms(),
            });
            let outcome = match checker.run(check, tree).await? {
                Ran::PassedBefore => CheckOutcome::Skipped,
                Ran::Passed { ms } => CheckOutcome::Passed { ms },
                Ran::NotPassed { run, ms } => {
                    let outcome = match run.outcome {
                        Outcome::TimedOut => CheckOutcome::TimedOut { ms },
                        Outcome::Passed | Outcome::Failed(_) => CheckOutcome::Failed {
                            ms,
                            target_ms: None,
                        },
                    };
                    failed.push((times.len(), check, run));
                    outcome
                }
            };
            times.push(CheckTime {
                name: check.name.clone(),
                outcome,
            });
        }
        let mut blamed = Vec::new();
        if !failed.is_empty() {
            let target_tree = {
                let git = git.clone();
                blocking(move || git.tree_of(base)).await??
            };
            for (index, check, run) in failed {
                let blame = match run.outcome {
                    Outcome::TimedOut => Blame::TimedOut(config.check.timeout(check)),
                    Outcome::Passed | Outcome::Failed(_) if target_tree == tree => Blame::Target,
                    Outcome::Passed | Outcome::Failed(_) => {
                        step(MergeStep::CheckingTarget {
                            check: check.name.clone(),
                            since_ms: wf_store::now_ms(),
                        });
                        let (blame, ran_ms) = match checker.run(check, target_tree).await? {
                            Ran::PassedBefore => (Blame::Work, None),
                            Ran::Passed { ms } => (Blame::Work, Some(ms)),
                            Ran::NotPassed { ms, .. } => (Blame::Target, Some(ms)),
                        };
                        if let CheckOutcome::Failed { target_ms, .. } = &mut times[index].outcome {
                            *target_ms = ran_ms;
                        }
                        blame
                    }
                };
                blamed.push(FailedCheck {
                    check: check.clone(),
                    tree,
                    run,
                    sandbox: sandbox.clone(),
                    blame,
                });
            }
        }
        // No check ran: each passed on this tree before. A merge tried again on the same tree
        // would otherwise write a run each time, and wake the dispatcher that tries it again.
        if times
            .iter()
            .all(|time| matches!(time.outcome, CheckOutcome::Skipped))
        {
            return Ok(blamed);
        }
        let device = self.device();
        let principal = self
            .read(loaded, move |state| state.principal_of(&device))
            .await?
            .ok_or(SessionError::NotBound)?;
        self.author(
            loaded,
            Actor::Daemon(principal),
            EventBody::CheckRun(CheckRun {
                task: item,
                stage,
                waited_ms,
                checks: times,
            }),
        )
        .await?;
        Ok(blamed)
    }
}

impl Daemon {
    /// Writes `text` on `item` as the daemon, naming the principal so that a blocker waits on
    /// them and not on a supervisor.
    pub(super) async fn comment_to_principal(
        &self,
        loaded: &Loaded,
        state: &State,
        principal: PrincipalKey,
        item: TaskId,
        kind: CommentKind,
        text: String,
    ) -> Result<CommentId, SessionError> {
        let text = match state.member(&principal) {
            Some(member) => format!("@{} {text}", member.handle),
            None => text,
        };
        let written = self
            .author(
                loaded,
                Actor::Daemon(principal),
                EventBody::Commented(Commented {
                    kind,
                    ..Commented::plain(item.into(), text)
                }),
            )
            .await?;
        Ok(CommentId::from(written.id()))
    }

    /// Tells of the checks that failed on the merge of the work of `item`, each to whoever can
    /// resolve it: what the work broke goes back to work as a change request per check, unless
    /// that happened too often since the principal last acted; what is not the work's fault, or
    /// what waits for the principal, is a blocker that keeps the item in `review`.
    pub(super) async fn checks_failed(
        &self,
        loaded: &Loaded,
        principal: PrincipalKey,
        item: TaskId,
        attempt: Attempt,
        target: &str,
        failed: Vec<FailedCheck>,
    ) -> Result<(), SessionError> {
        // The checks took a while: the principal may have acted on the item meanwhile.
        let state = self.snapshot(loaded).await?;
        let comment = |kind: CommentKind, text: String| {
            self.author(
                loaded,
                Actor::Daemon(principal),
                EventBody::Commented(Commented {
                    kind,
                    ..Commented::plain(item.into(), text)
                }),
            )
        };
        // The principal is named, so that the blocker waits on them and not on a supervisor.
        let to_principal = |text: String| match state.member(&principal) {
            Some(member) => format!("@{} {text}", member.handle),
            None => text,
        };
        let (by_work, not_by_work): (Vec<_>, Vec<_>) = failed
            .into_iter()
            .partition(|failed| failed.blame == Blame::Work);
        if by_work.is_empty() {
            for failed in &not_by_work {
                comment(CommentKind::Blocker, to_principal(failed.told(target))).await?;
            }
            return Ok(());
        }
        match state.after_failed_checks(item) {
            AfterFailedChecks::BackToWork { to } => {
                comment(CommentKind::CheckFailure, told_all(&by_work, target)).await?;
                if !not_by_work.is_empty() {
                    let text = format!(
                        "Not sent back for these, which are not the work's fault:\n\n{}",
                        told_all(&not_by_work, target)
                    );
                    comment(CommentKind::Plain, to_principal(text)).await?;
                }
                self.move_item(loaded, principal, item, to, None, attempt.by_session())
                    .await?;
            }
            AfterFailedChecks::WaitsForPrincipal { runs } => {
                let all: Vec<_> = by_work.iter().chain(&not_by_work).collect();
                let text = format!(
                    "The checks failed on the merge into {target} again, after {runs} failed runs \
                     since you last acted on the item, so the work is not sent back by itself. \
                     Resolve this to check it again and send it back with what fails.\n\n{}",
                    told_all(all, target)
                );
                comment(CommentKind::Blocker, to_principal(text)).await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(run: &[&str]) -> CheckConfig {
        CheckConfig {
            name: wf_core::name::CommandName::new("test").unwrap(),
            run: run.iter().map(|argument| argument.to_string()).collect(),
            timeout: Duration::from_secs(60),
        }
    }

    #[test]
    fn a_pass_is_kept_for_its_tree_command_and_sandbox_only() {
        let directory = tempfile::tempdir().unwrap();
        let passed = PassedChecks {
            directory: directory.path().join("checks-passed"),
        };
        let (tree, other_tree) = (GitOid::from_bytes([1; 20]), GitOid::from_bytes([2; 20]));
        let test = check(&["cargo", "test"]);
        let fence = SandboxConfig::default();
        assert!(!passed.contains(tree, &test, &fence));
        passed.insert(tree, &test, &fence).unwrap();
        assert!(passed.contains(tree, &test, &fence));
        assert!(!passed.contains(other_tree, &test, &fence));
        assert!(!passed.contains(tree, &check(&["cargo", "test", "--release"]), &fence));
        // The arguments are kept apart, not joined.
        assert!(!passed.contains(tree, &check(&["cargo test"]), &fence));
        assert!(!passed.contains(tree, &check(&["cargot", "est"]), &fence));
        // A pass in `[sandbox]` before it changed is not one in the changed sandbox.
        assert!(!passed.contains(tree, &test, &SandboxConfig::Off {}));
    }

    #[test]
    fn the_last_logs_of_each_check_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let logs = directory.path().join("check-logs");
        let runs = |check: &str| {
            let mut runs: Vec<_> = std::fs::read_dir(logs.join(check))
                .unwrap()
                .map(|run| run.unwrap().file_name().into_string().unwrap())
                .collect();
            runs.sort();
            runs
        };
        for check in ["test", "lint"] {
            std::fs::create_dir_all(logs.join(check)).unwrap();
        }
        for run in 0..LOGS_KEPT_PER_CHECK + 3 {
            let name = format!("20261021T1200{run:02}.000Z-abc1234.log");
            std::fs::write(logs.join("test").join(name), "").unwrap();
        }
        std::fs::write(
            logs.join("lint").join("20261021T120000.000Z-abc1234.log"),
            "",
        )
        .unwrap();

        prune_check_logs(&logs).unwrap();
        let kept = runs("test");
        assert_eq!(kept.len(), LOGS_KEPT_PER_CHECK);
        assert!(kept[0].starts_with("20261021T120003"), "{kept:?}");
        assert_eq!(runs("lint").len(), 1);
        prune_check_logs(&directory.path().join("never-checked")).unwrap();
    }

    #[test]
    fn old_passes_are_forgotten() {
        let directory = tempfile::tempdir().unwrap();
        let passed = PassedChecks {
            directory: directory.path().join("checks-passed"),
        };
        passed.prune(SystemTime::now()).unwrap();
        let (tree, test, fence) = (
            GitOid::from_bytes([1; 20]),
            check(&["cargo", "test"]),
            SandboxConfig::default(),
        );
        passed.insert(tree, &test, &fence).unwrap();
        passed.prune(SystemTime::now()).unwrap();
        assert!(passed.contains(tree, &test, &fence));
        passed
            .prune(SystemTime::now() + PASSES_KEPT_FOR + Duration::from_secs(1))
            .unwrap();
        assert!(!passed.contains(tree, &test, &fence));
    }
}
