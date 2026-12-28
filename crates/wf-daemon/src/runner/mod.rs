//! Running sessions: the daemon starts a harness for a work session, prompts it turn after turn
//! until the session ends, and applies what follows from the end to the item.

mod brief;
mod check;
mod check_turns;
mod claims;
mod dispatch;
mod drive;
mod end;
mod merge;
mod offered;
mod origin;
mod prepare;
mod pull_request;
mod records;
mod repositories;
mod resume;
pub(crate) mod snapshots;
mod start;
mod submit;
mod target;
#[cfg(test)]
mod testing;
mod usage;

pub(crate) use check_turns::CheckTurns;
pub(crate) use dispatch::run_dispatcher;
pub use merge::{AutoMerge, MergeProgress, MergeStep};
pub(crate) use merge::{MergeQueue, run_merger};
pub(crate) use origin::run_origin;
pub(crate) use pull_request::{PullRequests, run_pull_requests};
pub(crate) use records::SessionRecords;
pub use resume::{copy_session_record, session_continues, session_model};
pub use start::ensure_git_identity;
pub(crate) use start::{Workplace, confined_in};
pub(crate) use submit::SubmissionChecks;
pub(crate) use target::{TargetBranches, run_targets};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use wf_core::claims::TaskClaimed;
use wf_core::event::{Event, EventBody};
use wf_core::graph::Blocked;
use wf_core::history::RefusedCommit;
use wf_core::id::{CommentId, HashId, SessionId, TaskId, WorkforceId};
use wf_core::identity::Actor;
use wf_core::lifecycle::Interruption;
use wf_core::name::{AgentName, CommandName, HarnessName};
use wf_core::policy::BranchName;
use wf_core::remedy::Remedy;
use wf_core::session::{CommitId, SessionRole};
use wf_core::state::State;
use wf_harness::{AcpAgentConfig, Permissions};
use wf_nono::ChosenProfile;
use wf_store::{AuthorError, ReceiveError};
use wf_vcs::{GitCli, GitIdentity, VcsError};

use crate::command::CommandError;
use crate::domains::DomainAnswers;
use crate::machine_config::{MachineConfig, MachineConfigError, SandboxConfig};
use crate::sandbox::{ProbeOn, Sandbox, SandboxFault};
use crate::{Daemon, Loaded, StorageClosed};

/// Which commits of a submission the policy does not let into the history, why, and how the agent
/// changes them.
fn refused_commits(
    commits: &[RefusedCommit],
    base: CommitId,
    principal: Option<&GitIdentity>,
) -> String {
    let mut text =
        String::from("the policy does not let these commits into the history as they are:");
    for commit in commits {
        let mut why = Vec::new();
        if !commit.in_message.is_empty() {
            why.push(format!("names {}", commit.in_message.join(", ")));
        }
        if commit.by_agent {
            why.push("made in the name of an agent".to_string());
        }
        if let Some(trailer) = &commit.missing_trailer {
            why.push(format!("lacks the trailer `{trailer}`"));
        }
        text.push_str(&format!(
            "\n- {} {}: {}",
            commit.id.short(),
            commit.subject,
            why.join("; ")
        ));
    }
    text.push_str("\nChange them, then submit again.");
    if commits.iter().any(|commit| !commit.in_message.is_empty()) {
        text.push_str(&format!(
            " To reword: `git commit --amend` changes the last one; for earlier ones, `git reset \
             --soft {base}` and commit the work again."
        ));
    }
    if let Some(trailer) = commits
        .iter()
        .find_map(|commit| commit.missing_trailer.as_ref())
    {
        // An empty commit stays one, and a commit that has the trailer does not get it twice.
        text.push_str(&format!(
            " To add the trailer to every commit that lacks it: `git -c \
             trailer.ifexists=addIfDifferent rebase --exec \"git commit --amend --allow-empty \
             --no-edit --trailer '{trailer}'\" {base}`."
        ));
    }
    if let Some(principal) = principal {
        let variables: Vec<String> = principal
            .environment()
            .into_iter()
            .map(|(variable, value)| format!("{variable}='{}'", value.replace('\'', "'\\''")))
            .collect();
        text.push_str(&format!(
            " To give them the name of your principal: `{} git rebase --force-rebase --exec \
             'git commit --amend --no-edit --reset-author' {base}`.",
            variables.join(" ")
        ));
    }
    text
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("this machine is not bound to a member of the workforce")]
    NotBound,
    #[error("`{0}` is not an agent of this machine's member")]
    UnknownAgent(AgentName),
    #[error("harness `{0}` is not one wf knows how to start")]
    UnknownHarness(HarnessName),
    #[error("the workforce has no policy yet")]
    NoPolicy,
    #[error(transparent)]
    Store(#[from] wf_store::StoreError),
    #[error("the daemon stops")]
    Halted,
    #[error("the machine slept, and has not heard from the other devices since")]
    NotCaughtUp,
    #[error("this machine was removed from the workforce, so it runs no agents for it")]
    MachineRemoved,
    #[error("the target is not where the log says yet")]
    TargetMoving,
    #[error("there is no branch {0}, the target of the task, yet: `wf inbox` says what to do")]
    MissingTarget(BranchName),
    #[error("{0}, the target of the task, has not arrived yet")]
    AwaitingTarget(BranchName),
    #[error("{0} is the target of no task that is not finished, nor the policy's")]
    NotATarget(BranchName),
    #[error("{} is not in wf's repository", .0.short())]
    UnknownCommit(CommitId),
    #[error("{} is in the target already: there is nothing to adopt", .0.short())]
    InTarget(CommitId),
    #[error("{} goes on from the target, so there is nothing to adopt", .0.short())]
    AheadOfTarget(CommitId),
    #[error("the target is at {}", .branch.short())]
    TargetElsewhere { branch: CommitId },
    #[error("there is no task #{}", .0.short())]
    UnknownTask(TaskId),
    #[error("#{} is not work this device could not merge; it may have merged by now", .0.short())]
    NoFailedMerge(TaskId),
    #[error("#{} is archived", .0.short())]
    Archived(TaskId),
    #[error(transparent)]
    Claimed(#[from] TaskClaimed),
    #[error(transparent)]
    Blocked(#[from] Blocked),
    #[error("a {} session is already starting on #{}", .1.name(), .0.short())]
    Starting(TaskId, SessionRole),
    #[error("commit {} has not arrived from the device that has it yet", .0.short())]
    AwaitingCommit(CommitId),
    #[error("there is no session {}", .0.short())]
    UnknownSession(SessionId),
    #[error("the session runs on another machine")]
    NotOurs(SessionId),
    #[error("only a work session can be started this way")]
    NotWork,
    #[error(transparent)]
    Vcs(#[from] VcsError),
    #[error(transparent)]
    Forge(#[from] wf_vcs::ForgeError),
    #[error("the branch does not contain the tip of `{target}`, which moved since it was rebased")]
    BehindTarget { target: String },
    #[error("{}", refused_commits(.commits, *.base, .principal.as_ref()))]
    RefusedCommits {
        commits: Vec<RefusedCommit>,
        /// Whose name the commits must have, when some have an agent's.
        principal: Option<GitIdentity>,
        /// The commit of the target that the first of the work's commits is on.
        base: CommitId,
    },
    #[error(
        "the message for the target has what the policy leaves out of the history: {}",
        .names.join(", ")
    )]
    LeftOutOfMessage { names: Vec<String> },
    #[error(
        "the policy lands work as one commit (`[merge] landing = \"squash\"`), which needs a message"
    )]
    NoCommitMessage,
    #[error(
        "the policy has pull requests that do not name their task (`[merge] task_reference = \
         \"omitted\"`), so the agent writes what the pull request says"
    )]
    NoPullRequestMessage,
    #[error(
        "nothing would use the message: the policy neither squashes work into one commit nor \
         leaves tasks out of pull requests, or the work has no commits"
    )]
    UnusedMessage,
    #[error(
        "`[commits] merge_signing = \"device\"` of the machine config signs with the key of this \
         device, and the policy has the principal alone in the history (`[commits] attribution = \
         \"principal\"`)"
    )]
    DeviceSignsForPrincipal,
    #[error("the checks of the submission are running")]
    ChecksRunning,
    #[error(
        "#{} has open blockers: {}",
        .item.short(),
        .blockers.iter().map(|blocker| blocker.short()).collect::<Vec<_>>().join(", ")
    )]
    OpenBlockers {
        item: TaskId,
        blockers: Vec<CommentId>,
    },
    #[error(transparent)]
    Authoring(#[from] AuthorError),
    #[error(transparent)]
    Storage(#[from] StorageClosed),
    #[error(transparent)]
    MachineConfig(#[from] MachineConfigError),
    #[error(transparent)]
    SigningKey(#[from] wf_vcs::signing::SigningKeyError),
    /// It did not pass, which says nothing of the work. The fault of the machine says how full.
    #[error("the disk was full while the check `{0}` ran")]
    DiskFullDuringCheck(CommandName),
    #[error("cannot run a check")]
    Check(#[from] CommandError),
    #[error("cannot run the prepare command of the machine config")]
    PrepareCommand(#[source] CommandError),
    #[error(
        "the prepare command of the machine config {failure}; its log is {}:\n{tail}",
        log.display()
    )]
    PrepareFailed {
        failure: prepare::PrepareFailure,
        tail: String,
        log: PathBuf,
    },
    #[error(transparent)]
    NoSandbox(#[from] SandboxFault),
    #[error("{path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("a background task did not finish")]
    Task(#[from] tokio::task::JoinError),
}

impl SessionError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::UnknownHarness(_) => {
                Some(Remedy::run("see what each agent runs", "wf agent list"))
            }
            Self::TargetMoving => Some(Remedy::new("adopt again once it is")),
            Self::UnknownCommit(_) => Some(Remedy::run(
                "push the rewrite to a branch of `wf` first",
                "git push wf <branch>",
            )),
            Self::AheadOfTarget(_) => Some(Remedy::new("push it instead")),
            Self::TargetElsewhere { .. } => {
                Some(Remedy::new("look at it, and adopt that if it is right"))
            }
            Self::Archived(item) => Some(Remedy::run(
                "unarchive it first",
                format!("wf task unarchive {}", item.short()),
            )),
            Self::Claimed(error) => Some(error.remedy()),
            Self::Blocked(error) => error.remedy(),
            Self::Vcs(error) => error.remedy(),
            Self::Forge(error) => error.remedy(),
            Self::BehindTarget { .. } => {
                Some(Remedy::new("submit again to rebase it onto the new tip"))
            }
            Self::RefusedCommits { .. } => None,
            Self::LeftOutOfMessage { .. } => Some(Remedy::new("reword it, then submit again")),
            Self::NoCommitMessage => Some(Remedy::run(
                "give the message of that commit",
                "wf work submit --note \"<what the reviewer should know>\" \
                 --message \"<commit message>\"",
            )),
            Self::NoPullRequestMessage => Some(Remedy::run(
                "give its title, an empty line and its text",
                "wf work submit --note \"<what the reviewer should know>\" \
                 --message \"<pull request>\"",
            )),
            Self::UnusedMessage => Some(Remedy::new("submit without --message")),
            Self::DeviceSignsForPrincipal => Some(Remedy::new(
                "set `merge_signing` to \"as_configured\" or \"unsigned\" in the machine config",
            )),
            Self::ChecksRunning => Some(Remedy::new(
                "end your turn; you are told when they are done",
            )),
            Self::OpenBlockers { item, blockers } => Some(Remedy::run(
                "end your turn to wait for the answer, or resolve each yourself, then submit again",
                format!(
                    "wf comment {} \"<why>\" {}",
                    item.short(),
                    blockers
                        .iter()
                        .map(|blocker| format!("--resolve {}", blocker.short()))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            )),
            Self::Authoring(error) => error.remedy(),
            Self::NoSandbox(fault) => Some(fault.remedy()),
            Self::NotBound
            | Self::UnknownAgent(_)
            | Self::NoPolicy
            | Self::Store(_)
            | Self::Halted
            | Self::NotCaughtUp
            | Self::MachineRemoved
            | Self::InTarget(_)
            | Self::MissingTarget(_)
            | Self::AwaitingTarget(_)
            | Self::NotATarget(_)
            | Self::UnknownTask(_)
            | Self::NoFailedMerge(_)
            | Self::Starting(..)
            | Self::AwaitingCommit(_)
            | Self::UnknownSession(_)
            | Self::NotOurs(_)
            | Self::NotWork
            | Self::Storage(_)
            | Self::MachineConfig(_)
            | Self::SigningKey(_)
            | Self::DiskFullDuringCheck(_)
            | Self::Check(_)
            | Self::PrepareCommand(_)
            | Self::PrepareFailed { .. }
            | Self::Io { .. }
            | Self::Task(_) => None,
        }
    }

    /// Whether something could not be written, so that the same call may succeed later, for
    /// example once there is space on the disk again.
    pub(crate) fn is_failed_write(&self) -> bool {
        match self {
            Self::Authoring(AuthorError::Receive(ReceiveError::Store(_)))
            | Self::Storage(_)
            | Self::Check(CommandError::Io { .. })
            | Self::PrepareCommand(CommandError::Io { .. })
            | Self::Io { .. } => true,
            Self::Authoring(
                AuthorError::Receive(ReceiveError::Invalid(_))
                | AuthorError::Build(_)
                | AuthorError::Policy(_)
                | AuthorError::SignedHlcInFuture
                | AuthorError::OwnFeedEquivocated
                | AuthorError::Sign(_),
            )
            | Self::NotBound
            | Self::NoPolicy
            | Self::Store(_)
            | Self::Halted
            | Self::NotCaughtUp
            | Self::MachineRemoved
            | Self::TargetMoving
            | Self::MissingTarget(_)
            | Self::AwaitingTarget(_)
            | Self::NotATarget(_)
            | Self::UnknownCommit(_)
            | Self::InTarget(_)
            | Self::AheadOfTarget(_)
            | Self::TargetElsewhere { .. }
            | Self::UnknownAgent(_)
            | Self::UnknownHarness(_)
            | Self::UnknownTask(_)
            | Self::NoFailedMerge(_)
            | Self::Archived(_)
            | Self::Claimed(_)
            | Self::Blocked(_)
            | Self::Starting(..)
            | Self::AwaitingCommit(_)
            | Self::UnknownSession(_)
            | Self::NotOurs(_)
            | Self::NotWork
            | Self::Vcs(_)
            | Self::Forge(_)
            | Self::BehindTarget { .. }
            | Self::RefusedCommits { .. }
            | Self::LeftOutOfMessage { .. }
            | Self::NoCommitMessage
            | Self::NoPullRequestMessage
            | Self::UnusedMessage
            | Self::DeviceSignsForPrincipal
            | Self::ChecksRunning
            | Self::OpenBlockers { .. }
            | Self::DiskFullDuringCheck(_)
            | Self::MachineConfig(_)
            | Self::SigningKey(_)
            | Self::Task(_)
            | Self::Check(
                CommandError::Empty(_)
                | CommandError::Vcs(_)
                | CommandError::Sandbox(_)
                | CommandError::Task(_),
            )
            | Self::PrepareCommand(
                CommandError::Empty(_)
                | CommandError::Vcs(_)
                | CommandError::Sandbox(_)
                | CommandError::Task(_),
            )
            | Self::PrepareFailed { .. }
            | Self::NoSandbox(_) => false,
        }
    }
}

/// Tells the task of a running session that it has ended and its harness is to be stopped.
#[derive(Clone, Copy)]
enum Stop {
    /// Cancel the turn that is running.
    Now,
    /// The agent ended the session from inside its turn, so it is still waiting for the answer
    /// of the command that did: let it finish the turn, within a grace period.
    AfterTurn,
}

/// How long an agent that ended its own session gets to finish its turn.
const GRACE: Duration = Duration::from_secs(20);

/// How long a harness may take to start and open its session. Wrappers such as `npx` may first
/// download the agent.
const START_TIMEOUT: Duration = Duration::from_secs(180);

/// How long a turn of an agent may go without a word from it, while no permission request of it
/// waits, before the session ends: the harness has stopped answering. Longer than any quiet tool
/// call, such as a build, should take.
pub(crate) const SILENCE_LIMIT: Duration = Duration::from_secs(20 * 60);

/// How long a cancelled turn may take to end before the harness is closed anyway.
const CANCEL_GRACE: Duration = Duration::from_secs(20);

/// The sessions this daemon is running. Lost with the process, which is why a daemon that starts
/// resumes every live session of its machine, or ends it.
#[derive(Default)]
pub(crate) struct Runners {
    running: Mutex<BTreeMap<SessionId, mpsc::UnboundedSender<Stop>>>,
    /// The tasks of the sessions, to wait for when the daemon halts.
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// How long a halting daemon waits for its sessions' harnesses to close.
const HALT_GRACE: Duration = Duration::from_secs(40);

impl Runners {
    fn add(&self, session: SessionId, stop: mpsc::UnboundedSender<Stop>) {
        self.lock().insert(session, stop);
    }

    fn track(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    /// Stops every session's harness and waits until they are closed, at most [`HALT_GRACE`].
    pub(crate) async fn halt(&self) {
        for (_, stop) in std::mem::take(&mut *self.lock()) {
            let _ = stop.send(Stop::Now);
        }
        let waited = tokio::time::Instant::now();
        while waited.elapsed() < HALT_GRACE {
            let running = {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                tasks.retain(|task| !task.is_finished());
                !tasks.is_empty()
            };
            if !running {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Stops the task of `session`, if it runs here.
    fn stop(&self, session: SessionId, how: Stop) {
        if let Some(stop) = self.lock().remove(&session) {
            let _ = stop.send(how);
        }
    }

    /// The sessions whose tasks run here.
    fn running(&self) -> Vec<SessionId> {
        self.lock().keys().copied().collect()
    }

    pub(crate) fn is_running(&self, session: SessionId) -> bool {
        self.lock().contains_key(&session)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<SessionId, mpsc::UnboundedSender<Stop>>> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The sessions starting right now, by item and role, so that two starts of one session, such as
/// one by hand and one by the dispatcher, do not both see it free. Different roles on one item,
/// such as reviews of different steps, start side by side.
#[derive(Default)]
pub(crate) struct StartLocks {
    starting: Mutex<std::collections::BTreeSet<(TaskId, SessionRole)>>,
}

pub(crate) struct StartLock<'a> {
    locks: &'a StartLocks,
    key: (TaskId, SessionRole),
}

impl StartLocks {
    /// The lock of a session of `role` on `item`, or `None` while someone else holds it.
    fn take(&self, item: TaskId, role: &SessionRole) -> Option<StartLock<'_>> {
        let mut starting = self
            .starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = (item, role.clone());
        // Built only when taken: a lock built and dropped here would release the holder's, and
        // deadlock on `starting` besides.
        starting
            .insert(key.clone())
            .then(|| StartLock { locks: self, key })
    }
}

impl Drop for StartLock<'_> {
    fn drop(&mut self) {
        self.locks
            .starting
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.key);
    }
}

/// What a session is, to run it.
struct Run {
    workforce: WorkforceId,
    session: SessionId,
    item: TaskId,
    role: SessionRole,
    agent: AgentName,
    /// The harness of the agent, and the command that starts it.
    harness: HarnessName,
    command: AcpAgentConfig,
    model: Option<String>,
    /// The repository or directory the session runs in.
    directory: PathBuf,
    transcript: PathBuf,
    /// Where the agent's own id of the session is kept, to resume it after a restart.
    agent_session: PathBuf,
    begin: Begin,
    branch: String,
    target: String,
    /// The repository, opened once for the whole run.
    git: GitCli,
    nudges: u32,
    park_timeout: Duration,
    max_duration: Option<Duration>,
    /// How long only background work may run before the agent is asked about it.
    background_limit: Duration,
    permissions: Arc<dyn Permissions>,
    /// What answers nono about domains that are not listed, when somebody is asked.
    domains: Option<Arc<DomainAnswers>>,
    sandbox: Sandbox,
    /// What git in the agent's processes signs with and commits as.
    git_environment: Vec<(String, String)>,
    /// What the machine config gives the agent in its environment.
    environment: crate::machine_config::EnvironmentConfig,
    autonomy_permissions: wf_core::autonomy::PermissionMode,
    /// The highest version of ACP to speak to the harness.
    protocol: wf_harness::Protocol,
    /// The machine config the session starts with, which says what to scrub.
    machine_config: MachineConfig,
}

impl Run {
    /// How the agent is confined, for the log line that says it started.
    fn isolation(&self) -> &'static str {
        match (&self.sandbox, self.autonomy_permissions) {
            (Sandbox::Nono(_), _) => "",
            (Sandbox::Off, wf_core::autonomy::PermissionMode::Allow) => {
                " without a sandbox, so what it may do is asked"
            }
            (
                Sandbox::Off,
                wf_core::autonomy::PermissionMode::Ask | wf_core::autonomy::PermissionMode::Deny,
            ) => " without a sandbox",
            (Sandbox::External, _) => " in the machine's own sandbox",
        }
    }
}

/// How the task of a session begins.
enum Begin {
    /// A new session, once its repository or directory is made as `preparation` says. It goes on
    /// in the conversation of `continues` if that can be opened, and else in a new one, which is
    /// told the brief.
    New {
        preparation: Preparation,
        continues: Option<Continued>,
    },
    /// The conversation the agent had in the session before this daemon started.
    Resume(resume::AgentSessionRecord),
}

/// The conversation of the task's previous work session, which a new one goes on in.
struct Continued {
    session: SessionId,
    record: resume::AgentSessionRecord,
}

/// What a new session's task does before its agent starts: make the repository or directory it
/// runs in, and prepare a repository it made. It can take a while, as a prepare command copies a
/// build cache, so the start of the session does not wait for it.
struct Preparation {
    /// The commit the log names as the start of the work, brought to the item's branch.
    head: Option<CommitId>,
    /// What prepares a repository made for the session, as the machine config says.
    prepare: Option<crate::machine_config::PrepareConfig>,
}

/// How the setup of a new session went.
enum SetUp {
    /// Its agent starts.
    Ready,
    /// Someone ended the session, or stopped its task, meanwhile.
    Stopped,
    Failed(Interruption),
}

/// How the task of a session ends.
enum End {
    /// Someone else ended the session, or stopped it.
    Over,
    Interrupt(Interruption),
}

pub(crate) async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, SessionError> {
    tokio::task::spawn_blocking(job)
        .await
        .map_err(SessionError::Task)
}

impl Daemon {
    pub(crate) async fn snapshot(&self, loaded: &Loaded) -> Result<Arc<State>, StorageClosed> {
        loaded.storage.with(|replica| replica.shared_state()).await
    }

    /// Runs `read` on the state where it lives, so that only its answer is copied out.
    pub(crate) async fn read<T: Send + 'static>(
        &self,
        loaded: &Loaded,
        read: impl FnOnce(&State) -> T + Send + 'static,
    ) -> Result<T, StorageClosed> {
        loaded
            .storage
            .with(move |replica| read(replica.state()))
            .await
    }

    /// The config of this machine, read anew so that edits apply to the next session. A config
    /// that cannot be read is remembered as a machine fault until a read finds it fixed.
    pub(crate) fn machine_config(&self) -> Result<MachineConfig, MachineConfigError> {
        let config = match &self.launch.machine_config {
            Some(path) => MachineConfig::load(path),
            None => Ok(MachineConfig::default()),
        };
        self.faults
            .note_config_read(config.as_ref().err().map(ToString::to_string));
        if let Ok(config) = &config {
            self.notifications.config_read(&config.notify);
            self.scrubbers.note_config(config);
        }
        config
    }

    /// The sandbox `agent` runs `harness` in, as `config` says. nono has passed the probe as it
    /// is now, or this fails.
    pub(crate) async fn sandbox_of(
        &self,
        config: &MachineConfig,
        workforce: WorkforceId,
        agent: &AgentName,
        harness: &HarnessName,
    ) -> Result<Sandbox, SandboxFault> {
        let harness = wf_harness::KnownHarness::from_name(harness.as_str());
        let environment = config.environment_of(agent);
        let own = config.profile_of(agent);
        self.probed(config, workforce, own, &environment, harness)
            .await
    }

    /// The sandbox of checks, as [`Daemon::sandbox_of`] an agent.
    pub(crate) async fn sandbox_of_checks(
        &self,
        config: &MachineConfig,
        workforce: WorkforceId,
    ) -> Result<Sandbox, SandboxFault> {
        self.probed(config, workforce, None, &config.environment, None)
            .await
    }

    /// The sandbox of what runs for `workforce`, with the profile `own` in place of the workforce's.
    async fn probed(
        &self,
        config: &MachineConfig,
        workforce: WorkforceId,
        own: Option<ChosenProfile>,
        environment: &crate::machine_config::EnvironmentConfig,
        harness: Option<wf_harness::KnownHarness>,
    ) -> Result<Sandbox, SandboxFault> {
        let sandbox = match &config.sandbox {
            None => return Err(SandboxFault::NotSetUp),
            Some(SandboxConfig::Off) => return Ok(Sandbox::Off),
            Some(SandboxConfig::External) => return Ok(Sandbox::External),
            Some(SandboxConfig::Nono(sandbox)) => sandbox,
        };
        let profile = own.unwrap_or_else(|| sandbox.profile_of(&workforce));
        let mut environment = environment.clone();
        crate::command::mark_as_daemon_command(&mut environment, &self.launch.data_dir);
        let on = ProbeOn {
            machine: &self.launch.machine,
            data_dir: &self.launch.data_dir,
            socket: &self.launch.socket,
            machine_config: self.launch.machine_config.as_deref(),
            environment: &environment,
            harness,
            wf: &self.launch.data_dir.bin().join("wf"),
            internet: match self.launch.network {
                wf_net::Network::Internet | wf_net::Network::InternetWithRelay(_) => true,
                wf_net::Network::Direct => false,
            },
        };
        let probed = self.probes.passed(sandbox.nono, &profile, on).await?;
        Ok(Sandbox::Nono(Box::new(probed)))
    }

    /// Writes an event as the device. `actor` says on whose behalf. What an agent or the daemon
    /// writes is scrubbed.
    pub(crate) async fn author(
        &self,
        loaded: &Loaded,
        actor: Actor,
        body: EventBody,
    ) -> Result<Event, SessionError> {
        if self.write_fails(&body) {
            return Err(SessionError::Io {
                path: PathBuf::from("the log"),
                source: std::io::Error::other("write failed on purpose"),
            });
        }
        let body = match &actor {
            Actor::Principal(_) => body,
            Actor::Agent { session, .. } => self.scrub_body(loaded, Some(*session), body).await.0,
            Actor::Daemon(_) => self.scrub_body(loaded, None, body).await.0,
        };
        let signer = self.signer().clone();
        let now_ms = wf_store::now_ms();
        Ok(loaded
            .storage
            .with(move |replica| replica.author(&signer, actor, now_ms, body))
            .await??)
    }

    pub(crate) fn principal_of_device(
        &self,
        state: &State,
    ) -> Result<wf_core::identity::PrincipalKey, SessionError> {
        state
            .principal_of(&self.device())
            .ok_or(SessionError::NotBound)
    }

    pub(crate) fn harness_command(&self, harness: &HarnessName) -> Option<AcpAgentConfig> {
        self.launch.harnesses.get(harness).cloned().or_else(|| {
            wf_harness::KnownHarness::from_name(harness.as_str()).map(|known| known.command())
        })
    }

    pub(crate) fn workforce_directory(&self, workforce: WorkforceId) -> PathBuf {
        self.launch.data_dir.workforce(&workforce)
    }

    /// The bare repository of a workforce on this machine, where the daemon runs git.
    pub(crate) fn bare_repository(&self, workforce: WorkforceId) -> PathBuf {
        wf_vcs::bare_repository(&self.workforce_directory(workforce))
    }

    /// The bare repository of a workforce, opened the first time it is there and kept. `None`
    /// while it is not made yet.
    pub(crate) async fn open_bare_repository(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
    ) -> Result<Option<GitCli>, SessionError> {
        if let Some(git) = loaded.bare.get() {
            return Ok(Some(git.clone()));
        }
        let repository = self.bare_repository(workforce);
        if !repository.join("HEAD").is_file() {
            return Ok(None);
        }
        let git = blocking(move || GitCli::open(&repository)).await??;
        Ok(Some(loaded.bare.get_or_init(|| git).clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_of_git_reads_once_in_the_chain() {
        let git = || VcsError::NoBranch("wf/k3f9".into());
        assert_eq!(
            crate::explain(&SessionError::from(git())),
            git().to_string()
        );
    }

    #[test]
    fn each_cause_of_a_check_that_cannot_run_is_a_message_of_its_own() {
        let error = SessionError::from(CommandError::Io {
            path: PathBuf::from("/checks/test.log"),
            source: std::io::Error::other("denied"),
        });
        assert_eq!(
            wf_core::error_messages(&error),
            ["cannot run a check", "/checks/test.log", "denied"]
        );
        assert_eq!(
            crate::explain(&error),
            "cannot run a check: /checks/test.log: denied"
        );
    }
}
