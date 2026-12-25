//! Preparing a new agent repository before its agent starts, with the command `[prepare]` in the
//! machine config names, such as one that copies a build cache into it. wf only runs it: what it
//! does is the principal's.

use std::borrow::Cow;
use std::process::ExitStatus;
use std::time::Duration;

use wf_core::name::CommandName;

use super::{Run, SessionError};
use crate::Daemon;
use crate::command::{Confinement, Outcome};
use crate::machine_config::PrepareConfig;
use crate::sandbox::Access;

/// The variable that names the check worktree of the workforce to the command: the checks build
/// there, so its build output is close to the tip of the target.
const CHECK_DIRECTORY: &str = "WF_CHECK_DIRECTORY";

/// How the command of `[prepare]` did not pass.
#[derive(Debug)]
pub enum PrepareFailure {
    Failed(ExitStatus),
    TimedOut(Duration),
}

impl std::fmt::Display for PrepareFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PrepareFailure::Failed(status) => write!(formatter, "failed with {status}"),
            PrepareFailure::TimedOut(timeout) => write!(
                formatter,
                "was stopped after {}",
                humantime::format_duration(*timeout)
            ),
        }
    }
}

impl Daemon {
    /// Runs the command of `prepare` in the repository just made for `run`'s session, confined as
    /// the session's agent is, with the check worktree named in [`CHECK_DIRECTORY`]. Its log
    /// ([`crate::data_dir::DataDir::prepare_log`]) is there while it runs, and kept when it does
    /// not pass.
    pub(super) async fn prepare_repository(
        &self,
        run: &Run,
        prepare: &PrepareConfig,
    ) -> Result<(), SessionError> {
        let (session, directory) = (run.session, run.directory.as_path());
        let workforce_directory = self.workforce_directory(run.workforce);
        let mut environment = run.environment.clone();
        let check_worktree = self.launch.data_dir.check_worktree(&run.workforce);
        environment.set.insert(
            CHECK_DIRECTORY.to_string(),
            check_worktree.to_string_lossy().into_owned(),
        );
        crate::command::mark_as_daemon_command(&mut environment, &self.launch.data_dir);
        let sandbox_directory = workforce_directory.join("sandbox");
        // Its own, as a sandbox command may write beside the access file, and removed after it.
        let sandbox_directory = sandbox_directory.join(format!("prepare-{session}"));
        let (access_file, git_config) = (
            sandbox_directory.join("prepare.json"),
            sandbox_directory.join("prepare.gitconfig"),
        );
        let log = self.launch.data_dir.prepare_log(&run.workforce, session);
        let git_directory = self.bare_repository(run.workforce);
        let confinement = Confinement::Agents {
            access: Box::new(Access {
                workforce: Some(run.workforce),
                directory,
                git_directory: Some(&git_directory),
                read: vec![check_worktree],
                socket: &self.launch.socket,
                approval_socket: None,
                data_dir: &self.launch.data_dir,
                machine_config: self.launch.machine_config.as_deref(),
                harness: None,
                report_config_files: None,
            }),
            sandbox: &run.sandbox,
            environment: Cow::Owned(environment),
            access_file: &access_file,
            git_config: &git_config,
        };
        let name = CommandName::new("prepare").expect("`prepare` is a command name");
        let run = confinement
            .run(&name, &prepare.run, prepare.timeout, &log)
            .await;
        // Not there when the command did not get as far as making it.
        let _ = std::fs::remove_dir_all(&sandbox_directory);
        let run = run.map_err(SessionError::PrepareCommand)?;
        let failure = match run.outcome {
            Outcome::Passed => {
                let _ = std::fs::remove_file(&log);
                return Ok(());
            }
            Outcome::Failed(status) => PrepareFailure::Failed(status),
            Outcome::TimedOut => PrepareFailure::TimedOut(prepare.timeout),
        };
        Err(SessionError::PrepareFailed {
            failure,
            tail: run.tail,
            log: run.log,
        })
    }
}
