//! Runs a command on code: a tree is checked out in a worktree, and the command runs there with
//! the environment of agents, in a sandbox, with a timeout, its output kept in a log. What the
//! outcome means is up to whoever asked, such as a check before a merge. `wf check` runs commands
//! the same way in a directory as it is.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use wf_core::name::CommandName;
use wf_core::session::{CommitId, GitOid};
use wf_harness::AcpAgentConfig;
use wf_vcs::{GitCli, VcsError};

use crate::DataDir;
use crate::machine_config::EnvironmentConfig;
pub use crate::sandbox::{Access, Sandbox};

/// How many lines of the end of the output a run returns.
const TAIL_LINES: usize = 40;
/// How much of the end of the log is read for those lines at most.
const TAIL_BYTES: u64 = 16 * 1024;

/// The variable that would put cargo's build output outside the check worktree, where the builds
/// of agent repositories mix into it.
const CARGO_TARGET_DIR: &str = "CARGO_TARGET_DIR";

/// The prefix of the variables wf sets for a session: `WF_SESSION`, `WF_SESSION_TOKEN`,
/// `WF_WORKFORCE`.
const SESSION_VARIABLES_PREFIX: &str = "WF_";

/// Where and how the daemon runs commands on code: in one worktree it checks trees out in,
/// confined as an agent working there would be.
pub(crate) struct CommandRunner<'a> {
    pub git: &'a GitCli,
    pub confinement: Confinement<'a>,
    /// Where the logs are kept: a directory per name and a file per run.
    pub logs: &'a Path,
}

/// Where a command runs, and how it is confined there: as an agent on this machine is.
pub enum Confinement<'a> {
    /// In the sandbox and environment the machine config gives agents.
    Agents {
        /// The directory it runs in, which [`Access::directory`] names, and what else the sandbox
        /// allows.
        access: Box<Access<'a>>,
        sandbox: &'a Sandbox,
        environment: Cow<'a, EnvironmentConfig>,
        /// Where the access file of the sandbox command is written.
        access_file: &'a Path,
        /// Where the git config the command runs with is written: see [`wf_vcs::config::write_unsigned_global_config`].
        git_config: &'a Path,
    },
    /// As this process is, which runs in a session and so in the sandbox and environment of its
    /// agent already, but without the session's variables.
    Session { directory: &'a Path },
}

impl<'a> Confinement<'a> {
    /// The confinement of a check: in `sandbox`, with the environment `environment` gives agents
    /// but without the cargo target directory of the machine's.
    pub fn for_checks(
        access: Access<'a>,
        sandbox: &'a Sandbox,
        environment: &'a EnvironmentConfig,
        access_file: &'a Path,
        git_config: &'a Path,
    ) -> Self {
        let mut environment = environment.clone();
        environment.set.remove(CARGO_TARGET_DIR);
        environment.inherit.retain(|name| name != CARGO_TARGET_DIR);
        Confinement::Agents {
            access: Box::new(access),
            sandbox,
            environment: Cow::Owned(environment),
            access_file,
            git_config,
        }
    }
}

/// What came of a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Passed,
    Failed(ExitStatus),
    /// It was stopped after the timeout, together with everything it started.
    TimedOut,
}

/// One run of a command.
#[derive(Debug, Clone)]
pub struct CommandRun {
    pub outcome: Outcome,
    /// The last lines of the output, stdout and stderr as they came.
    pub tail: String,
    /// The whole output.
    pub log: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    #[error("the command `{0}` is empty")]
    Empty(CommandName),
    #[error("cannot check the tree out")]
    Vcs(#[from] VcsError),
    #[error("{path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("a background task did not finish")]
    Task(#[source] tokio::task::JoinError),
}

impl CommandRunner<'_> {
    /// Checks `tree`, a tree or a commit, out in the worktree and runs `argv` there, without a
    /// shell, for `timeout` at most.
    pub async fn run(
        &self,
        tree: GitOid,
        name: &CommandName,
        argv: &[String],
        timeout: Duration,
    ) -> Result<CommandRun, CommandError> {
        let git = self.git.clone();
        let worktree = self.confinement.directory().to_path_buf();
        tokio::task::spawn_blocking(move || git.check_out_tree(&worktree, tree))
            .await
            .map_err(CommandError::Task)??;
        self.confinement
            .run(name, argv, timeout, &self.log_path(name, tree))
            .await
    }

    /// The log of a run of `name` on `tree` that starts now.
    fn log_path(&self, name: &CommandName, tree: GitOid) -> PathBuf {
        let started = jiff::Timestamp::now().strftime("%Y%m%dT%H%M%S%.3fZ");
        self.logs
            .join(name.as_str())
            .join(format!("{started}-{}.log", CommitId::Git(tree).short()))
    }
}

impl Confinement<'_> {
    /// The directory commands run in.
    pub fn directory(&self) -> &Path {
        match self {
            Confinement::Agents { access, .. } => access.directory,
            Confinement::Session { directory } => directory,
        }
    }

    /// Runs `argv` in the directory as it is, without a shell, for `timeout` at most, and
    /// writes its output to `log`.
    pub async fn run(
        &self,
        name: &CommandName,
        argv: &[String],
        timeout: Duration,
        log: &Path,
    ) -> Result<CommandRun, CommandError> {
        let Some((program, arguments)) = argv.split_first() else {
            return Err(CommandError::Empty(name.clone()));
        };
        // What it starts carries the mark, so that what leaves its group is found by it.
        let owner = crate::processes::Owner {
            mark: crate::processes::Mark::new_command_run(),
            // In a session, the command runs where the session does, whose end finds its orphans.
            place: match self {
                Confinement::Agents { access, .. } => Some(crate::processes::Place::new(
                    access.directory,
                    jiff::Timestamp::now(),
                    None,
                )),
                Confinement::Session { .. } => None,
            },
            spared: Vec::new(),
        };
        let io_error = |source| CommandError::Io {
            path: log.to_path_buf(),
            source,
        };
        if let Some(parent) = log.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        // Before the command is confined, which gives it access to files that exist.
        let output = std::fs::File::create(log).map_err(io_error)?;
        let errors = output.try_clone().map_err(io_error)?;
        // Set on the command, not on the process that starts it: the daemon may carry a mark of
        // its own, as one started by a check does, which confining it removes.
        let command = self.confined(
            AcpAgentConfig::new(program)
                .args(arguments.iter().cloned())
                .envs(owner.mark.variables()),
            log,
        )?;
        let mut process = tokio::process::Command::new(command.command());
        process
            .args(command.arguments())
            .current_dir(self.directory())
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(errors)
            // Its own process group, so that whatever it started can be stopped with it.
            .process_group(0)
            .kill_on_drop(true);
        if let Confinement::Session { .. } = self {
            // It runs with the session's environment, whose cargo target directory would put the
            // build outside the directory; confined as agents, the config leaves it out.
            process.env_remove(CARGO_TARGET_DIR);
            // The session's variables, its token among them, would let the command act as the
            // session; outside a session the agents' environment leaves them out already.
            for name in crate::environment::daemon_variables() {
                // That it runs in a sandbox stays true.
                if name.starts_with(SESSION_VARIABLES_PREFIX)
                    && name != crate::sandbox::ACCESS_VARIABLE
                {
                    process.env_remove(name);
                }
            }
        }
        // After the removals, which the mark is among when the daemon carries one.
        process.envs(command.environment());
        crate::inherit::only_stdio(&mut process);
        let mut child = process.spawn().map_err(|source| CommandError::Io {
            path: command.command().to_path_buf(),
            source,
        })?;
        // The group keeps the leader's id while any member lives, even once the leader is reaped.
        let running = Running {
            group: child.id().map(|id| nix::unistd::Pid::from_raw(id as i32)),
            owner: Some(owner),
        };
        let outcome = match tokio::time::timeout(timeout, child.wait()).await {
            Ok(status) => {
                let status = status.map_err(io_error)?;
                if status.success() {
                    Outcome::Passed
                } else {
                    Outcome::Failed(status)
                }
            }
            Err(_) => Outcome::TimedOut,
        };
        let stopped = running.stop().await;
        if stopped.running > 0 {
            tracing::warn!(
                "{}: {} still running after KILL",
                command.command().display(),
                crate::processes::processes(stopped.running)
            );
        }
        if matches!(outcome, Outcome::TimedOut) {
            child.wait().await.map_err(io_error)?;
        }
        let tail = tail(log, TAIL_LINES).map_err(io_error)?;
        Ok(CommandRun {
            outcome,
            tail,
            log: log.to_path_buf(),
        })
    }

    /// `command` in the sandbox, with the environment it is confined to, and with the git config
    /// of [`wf_vcs::config::write_unsigned_global_config`]. Its output goes to `log`.
    fn confined(
        &self,
        command: AcpAgentConfig,
        log: &Path,
    ) -> Result<AcpAgentConfig, CommandError> {
        let Confinement::Agents {
            access,
            sandbox,
            environment,
            access_file,
            git_config: git_config_path,
        } = self
        else {
            return Ok(command);
        };
        let io_error = |source| CommandError::Io {
            path: git_config_path.to_path_buf(),
            source,
        };
        wf_vcs::config::write_unsigned_global_config(git_config_path).map_err(io_error)?;
        let mut read = access.read.clone();
        // A program looks at what its output goes to, and git reads its config.
        read.extend([log.to_path_buf(), git_config_path.to_path_buf()]);
        let access = Access { read, ..**access };
        let command = sandbox
            .wrap(&access, command, access_file)
            .map_err(|source| CommandError::Io {
                path: access_file.to_path_buf(),
                source,
            })?;
        let mut environment = environment.clone().into_owned();
        environment.set.insert(
            wf_vcs::config::GLOBAL_CONFIG_VARIABLE.to_string(),
            git_config_path.to_string_lossy().into_owned(),
        );
        Ok(crate::environment::confine(
            command,
            &environment,
            crate::environment::daemon_variables(),
        ))
    }
}

/// What a run of a command started, which must not write to its directory after the run, or into
/// the next one: stopped once the command ended, or at once when the run is dropped midway, as
/// when the session or the daemon whose check it is stops.
struct Running {
    /// The command's process group.
    group: Option<nix::unistd::Pid>,
    /// What finds what left the group; `None` once it was stopped.
    owner: Option<crate::processes::Owner>,
}

impl Running {
    /// Kills the group, and stops what left it, giving it time to end.
    async fn stop(mut self) -> crate::processes::Stopped {
        self.kill_group();
        let owner = self.owner.clone().expect("a run is stopped once");
        let stopped = crate::processes::stop(owner).await;
        // Stopped: a drop now has nothing left to do. Dropped while it stops, it kills them all.
        self.owner = None;
        stopped
    }

    fn kill_group(&self) {
        if let Some(group) = self.group {
            // The group may be gone already; then there is nothing left to stop.
            let _ = nix::sys::signal::killpg(group, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

impl Drop for Running {
    /// The run was dropped midway: what it started is killed before what holds the directory
    /// after it, such as the turn at the checks, is dropped.
    fn drop(&mut self) {
        if let Some(owner) = self.owner.take() {
            self.kill_group();
            crate::processes::kill_now(&owner);
        }
    }
}

/// Marks `environment` as that of the commands the daemon of `data_dir` runs, by which a daemon
/// that starts finds what an earlier one left running.
pub(crate) fn mark_as_daemon_command(environment: &mut EnvironmentConfig, data_dir: &DataDir) {
    let mark = crate::processes::Mark::DaemonCommands(data_dir.root().to_path_buf());
    environment.set.extend(
        mark.variables()
            .into_iter()
            .map(|(name, value)| (name.to_string(), value)),
    );
}

/// The last `lines` lines of the file at `path`, read from its last [`TAIL_BYTES`].
pub fn tail(path: &Path, lines: usize) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    let start = length.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    // Read from the middle of the log, the first line is only the end of one.
    let all: Vec<&str> = text.lines().skip(usize::from(start > 0)).collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::os::unix::process::ExitStatusExt;

    use wf_vcs::testing::{TestRepository, git_in};

    use super::*;
    use crate::processes::testing::{ends, sleeper_pid};

    /// A repository with one commit, whose tree has `file.txt`, and a place for the worktree,
    /// the logs and the access file.
    struct Setup {
        repository: TestRepository,
        tree: GitOid,
    }

    impl Setup {
        fn new() -> Self {
            let repository = TestRepository::new();
            let directory = repository.directory();
            repository.write(&directory, "file.txt", "from the tree\n");
            repository.commit(&directory, "from the tree");
            let tree = git_in(&directory, &["rev-parse", "HEAD^{tree}"])
                .parse()
                .unwrap();
            Self { repository, tree }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.repository.root.path().join(name)
        }

        async fn run_with(
            &self,
            environment: &EnvironmentConfig,
            argv: &[&str],
            timeout: Duration,
        ) -> CommandRun {
            self.run_in(&Sandbox::Off, environment, argv, timeout).await
        }

        async fn run_in(
            &self,
            sandbox: &Sandbox,
            environment: &EnvironmentConfig,
            argv: &[&str],
            timeout: Duration,
        ) -> CommandRun {
            let (worktree, logs, access_file, git_config) = (
                self.path("check"),
                self.path("logs"),
                self.path("check.json"),
                self.path("check.gitconfig"),
            );
            let data_dir = DataDir::new(self.repository.root.path().to_path_buf());
            let runner = CommandRunner {
                git: &self.repository.git,
                confinement: Confinement::for_checks(
                    Access {
                        workforce: None,
                        directory: &worktree,
                        git_directory: None,
                        read: Vec::new(),
                        socket: Path::new("/nonexistent/daemon.sock"),
                        approval_socket: None,
                        data_dir: &data_dir,
                        machine_config: None,
                        harness: None,
                        report_config_files: None,
                    },
                    sandbox,
                    environment,
                    &access_file,
                    &git_config,
                ),
                logs: &logs,
            };
            let argv: Vec<String> = argv.iter().map(|arg| arg.to_string()).collect();
            runner
                .run(
                    self.tree,
                    &CommandName::new("test").unwrap(),
                    &argv,
                    timeout,
                )
                .await
                .unwrap()
        }

        async fn run(&self, argv: &[&str]) -> CommandRun {
            self.run_with(&EnvironmentConfig::default(), argv, Duration::from_secs(30))
                .await
        }
    }

    #[tokio::test]
    async fn a_command_that_succeeds_on_the_tree_passes() {
        let setup = Setup::new();
        let run = setup.run(&["cat", "file.txt"]).await;
        assert_eq!(run.outcome, Outcome::Passed);
        assert_eq!(run.tail, "from the tree");
        assert!(run.log.starts_with(setup.path("logs").join("test")));
        assert_eq!(
            std::fs::read_to_string(&run.log).unwrap(),
            "from the tree\n"
        );
    }

    #[tokio::test]
    async fn a_command_that_exits_with_an_error_fails() {
        let setup = Setup::new();
        let run = setup
            .run(&["sh", "-c", "echo out; echo broken >&2; exit 3"])
            .await;
        assert_eq!(run.outcome, Outcome::Failed(ExitStatus::from_raw(3 << 8)));
        assert_eq!(run.tail, "out\nbroken");
    }

    #[tokio::test]
    async fn the_arguments_reach_the_program_without_a_shell() {
        let setup = Setup::new();
        let run = setup.run(&["echo", "$HOME; ls"]).await;
        assert_eq!(run.tail, "$HOME; ls");
    }

    #[tokio::test]
    async fn a_command_that_runs_too_long_is_stopped_with_what_it_started() {
        let setup = Setup::new();
        let started = std::time::Instant::now();
        let run = setup
            .run_with(
                &EnvironmentConfig::default(),
                &[
                    "sh",
                    "-c",
                    "sleep 120 & echo $! > started.pid; echo working; sleep 30",
                ],
                Duration::from_millis(300),
            )
            .await;
        assert_eq!(run.outcome, Outcome::TimedOut);
        assert_eq!(run.tail, "working");
        assert!(started.elapsed() < Duration::from_secs(10));
        let started = sleeper_pid(&setup.path("check").join("started.pid"));
        assert!(ends(started), "what it started runs on");
    }

    #[tokio::test]
    async fn what_a_command_leaves_running_is_stopped_when_it_exits() {
        let setup = Setup::new();
        let run = setup
            .run(&["sh", "-c", "sleep 120 & echo $! > started.pid; exit 0"])
            .await;
        assert_eq!(run.outcome, Outcome::Passed);
        let started = sleeper_pid(&setup.path("check").join("started.pid"));
        assert!(ends(started), "what it started runs on");
    }

    #[tokio::test]
    async fn what_a_run_dropped_midway_started_is_stopped() {
        let setup = Setup::new();
        let pid_file = setup.path("check").join("started.pid");
        let started = tokio::select! {
            _ = setup.run(&[
                "sh",
                "-c",
                "sleep 120 & echo $! > started.tmp; mv started.tmp started.pid; wait",
            ]) => panic!("the command ended"),
            started = tokio::task::spawn_blocking(move || sleeper_pid(&pid_file)) => started.unwrap(),
        };
        // The run was dropped as the other branch completed.
        assert!(ends(started), "what it started runs on");
    }

    /// Set for this test binary when it runs one test alone in [`run_alone`].
    const ALONE: &str = "WF_TEST_ALONE";

    /// Runs the ignored test `name` of this binary in a process of its own with `variables` set,
    /// as the process that runs the command, and asserts that it passed.
    fn run_alone(name: &str, variables: &[(&str, &str)]) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored"])
            .env(ALONE, "1")
            .envs(variables.iter().copied())
            .output()
            .unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(output.status.success(), "{stdout}{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }

    /// Run by a daemon that carries a mark of its own, as one a check starts does: the command's
    /// mark must reach what it starts all the same.
    #[test]
    fn what_a_command_daemonized_is_stopped_when_it_exits() {
        use crate::processes::Mark;
        let (name, value) = Mark::new_command_run().variables().remove(0);
        run_alone(
            "command::tests::what_a_command_daemonized_is_stopped_when_it_exits_alone",
            &[(name, &value)],
        );
    }

    #[tokio::test]
    #[ignore = "runs alone, started by what_a_command_daemonized_is_stopped_when_it_exits"]
    async fn what_a_command_daemonized_is_stopped_when_it_exits_alone() {
        use crate::processes::testing::SLEEP;
        if std::env::var_os(ALONE).is_none() {
            return;
        }
        let setup = Setup::new();
        let pid_file = setup.path("sleeper.pid");
        let environment = EnvironmentConfig {
            inherit: Vec::new(),
            set: BTreeMap::from([(SLEEP.to_string(), pid_file.to_string_lossy().into_owned())]),
            ..EnvironmentConfig::default()
        };
        // It forks, leaves the command's session and forks again, so that init adopts it, and
        // the command exits once it runs.
        let daemonize = "if (fork) { sleep 1 until -e $ENV{WF_TEST_SLEEP}; exit } \
            POSIX::setsid(); exit if fork; \
            exec $ARGV[0], '--exact', 'processes::testing::sleeper', '--ignored'";
        let test_binary = std::env::current_exe().unwrap();
        let run = setup
            .run_with(
                &environment,
                &[
                    "perl",
                    "-MPOSIX",
                    "-e",
                    daemonize,
                    test_binary.to_str().unwrap(),
                ],
                Duration::from_secs(30),
            )
            .await;
        assert_eq!(run.outcome, Outcome::Passed, "{}", run.tail);
        assert!(ends(sleeper_pid(&pid_file)));
    }

    #[tokio::test]
    async fn only_the_end_of_the_output_is_returned_and_the_log_has_all_of_it() {
        let setup = Setup::new();
        let run = setup.run(&["seq", "1", "100"]).await;
        let expected: Vec<String> = (61..=100).map(|line| line.to_string()).collect();
        assert_eq!(run.tail, expected.join("\n"));
        assert_eq!(
            std::fs::read_to_string(&run.log).unwrap().lines().count(),
            100
        );
    }

    #[tokio::test]
    async fn the_environment_of_agents_applies_without_the_cargo_target_directory() {
        let setup = Setup::new();
        let environment = EnvironmentConfig {
            inherit: vec![CARGO_TARGET_DIR.to_string()],
            set: BTreeMap::from([
                (CARGO_TARGET_DIR.to_string(), "/shared/target".to_string()),
                ("WF_TEST_VALUE".to_string(), "set".to_string()),
            ]),
            ..EnvironmentConfig::default()
        };
        let run = setup
            .run_with(
                &environment,
                &["sh", "-c", "echo ${CARGO_TARGET_DIR-unset} $WF_TEST_VALUE"],
                Duration::from_secs(30),
            )
            .await;
        assert_eq!(run.tail, "unset set");
    }

    #[tokio::test]
    async fn each_run_checks_the_tree_out_again() {
        let setup = Setup::new();
        let worktree = setup.path("check");
        setup
            .run(&["sh", "-c", "echo edited > file.txt; echo stray > stray.txt"])
            .await;
        let run = setup.run(&["sh", "-c", "cat file.txt; ls"]).await;
        assert_eq!(run.tail, "from the tree\nfile.txt");
        assert!(!worktree.join("stray.txt").exists());
    }

    /// Commits in a new repository whose config signs with a stand-in for ssh-keygen, and fails
    /// unless the commit is signed: what the tests of signing do.
    const SIGNED_COMMIT: &str = r#"set -e
printf '#!/bin/sh\nfor last; do :; done\necho signature > "$last.sig"\n' > sign
chmod +x sign
git init --quiet signed
cd signed
git config user.name Test
git config user.email test@example.com
git config commit.gpgsign true
git config gpg.format ssh
git config user.signingkey "key::ssh-ed25519 AAAAfake"
git config gpg.ssh.program "$PWD/../sign"
git commit --quiet --allow-empty -m signed
git cat-file commit HEAD | grep -q gpgsig"#;

    #[tokio::test]
    async fn a_repository_that_signs_signs_in_a_command_and_not_in_a_session() {
        let setup = Setup::new();
        let run = setup.run(&["sh", "-c", SIGNED_COMMIT]).await;
        assert_eq!(run.outcome, Outcome::Passed, "{}", run.tail);

        // A session turns signing off for every repository, its tests' included.
        let session = EnvironmentConfig {
            inherit: Vec::new(),
            set: wf_vcs::CommitSigning::Unsigned
                .environment()
                .into_iter()
                .collect(),
            ..EnvironmentConfig::default()
        };
        let run = setup
            .run_with(
                &session,
                &["sh", "-c", SIGNED_COMMIT],
                Duration::from_secs(30),
            )
            .await;
        assert!(matches!(run.outcome, Outcome::Failed(_)), "{}", run.tail);
    }

    #[test]
    fn in_a_session_a_command_runs_in_the_directory_as_it_is_without_the_cargo_target_directory_and_the_session_variables()
     {
        run_alone(
            "command::tests::a_command_in_a_session_alone",
            &[
                (CARGO_TARGET_DIR, "/shared/target"),
                ("WF_SESSION", "s1"),
                (crate::caller::SESSION_TOKEN_VARIABLE, "token"),
                ("WF_WORKFORCE", "w1"),
            ],
        );
    }

    #[tokio::test]
    #[ignore = "runs alone, started by in_a_session_a_command_runs_in_the_directory_as_it_is_..."]
    async fn a_command_in_a_session_alone() {
        if std::env::var_os(ALONE).is_none() {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("file.txt"), "uncommitted\n").unwrap();
        let log = directory.path().join("logs").join("test.log");
        let argv: Vec<String> = [
            "sh",
            "-c",
            "cat file.txt; echo ${CARGO_TARGET_DIR-unset}; env | grep -E '^WF_(SESSION|WORKFORCE)' || echo none",
        ]
        .map(String::from)
        .to_vec();
        let run = Confinement::Session {
            directory: directory.path(),
        }
        .run(
            &CommandName::new("test").unwrap(),
            &argv,
            Duration::from_secs(30),
            &log,
        )
        .await
        .unwrap();
        assert_eq!(run.outcome, Outcome::Passed);
        assert_eq!(run.tail, "uncommitted\nunset\nnone");
        assert_eq!(run.log, log);
    }
}
