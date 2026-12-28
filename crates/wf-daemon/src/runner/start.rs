//! Starting sessions: the repository or directory a session runs in, its harness and sandbox.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::mpsc;
use wf_core::autonomy::PermissionMode;
use wf_core::continuation::{NextWork, RunsOn};
use wf_core::event::{EventBody, SessionStarted};
use wf_core::id::{HashId, SessionId, TaskId, WorkforceId};
use wf_core::identity::{Actor, AgentId, PrincipalKey};
use wf_core::item::TaskEntry;
use wf_core::lifecycle::{Interruption, SessionEnd};
use wf_core::name::{AgentName, HarnessName};
use wf_core::policy::AttributionConfig;
use wf_core::session::{MachineFault, SessionRole};
use wf_core::state::{AgentDefinition, State};
use wf_harness::{AcpAgentConfig, Permission, PermissionRequest, Permissions};
use wf_nono::NonoError;
use wf_vcs::{GitCli, VcsError, remove_agent_repository, session_directory, task_branch};

use super::drive::run_session;
use super::resume::{AgentSessionRecord, record_path};
use super::target::TargetAt;
use super::{Begin, Continued, Preparation, Run, SessionError, SetUp, Stop, blocking};
use crate::decide::{AgentContext, Asked, DeciderRequest, Deciding, TaskContext};
use crate::domains::DomainAnswers;
use crate::machine_config::{EnvironmentConfig, MachineConfig, PrepareConfig};
use crate::sandbox::{Confined, Sandbox};
use crate::{Daemon, Loaded};

/// The agent as the session's sandbox runs it, to be started once. What goes wrong stops the session,
/// so that an agent never runs unconfined by mistake.
pub(super) fn confined(
    daemon: &Daemon,
    run: &Run,
    approval_socket: Option<&Path>,
    agent: AcpAgentConfig,
) -> Result<Confined, NonoError> {
    confined_in(
        daemon,
        &run.sandbox,
        &run.harness,
        Workplace {
            workforce: run.workforce,
            directory: &run.directory,
            git_directory: Some(&daemon.bare_repository(run.workforce)),
            approval_socket,
        },
        &run.environment,
        &run.session.to_string(),
        agent,
    )
}

/// Where and for whom an agent works in a sandbox.
pub(crate) struct Workplace<'a> {
    pub(crate) workforce: WorkforceId,
    pub(crate) directory: &'a Path,
    /// Where git in `directory` reads objects from.
    pub(crate) git_directory: Option<&'a Path>,
    /// Where nono asks about domains that are not listed, when somebody answers.
    pub(crate) approval_socket: Option<&'a Path>,
}

/// `agent`, which runs `harness`, in `sandbox`, working at `workplace` with `environment`. `name`
/// tells its nono profile from those of others in the workforce.
pub(crate) fn confined_in(
    daemon: &Daemon,
    sandbox: &Sandbox,
    harness: &HarnessName,
    workplace: Workplace<'_>,
    environment: &EnvironmentConfig,
    name: &str,
    agent: AcpAgentConfig,
) -> Result<Confined, NonoError> {
    let Workplace {
        workforce,
        directory,
        git_directory,
        approval_socket,
    } = workplace;
    let access = crate::sandbox::Access {
        directory,
        git_directory,
        read: Vec::new(),
        socket: &daemon.launch.socket,
        approval_socket,
        data_dir: &daemon.launch.data_dir,
        machine_config: daemon.launch.machine_config.as_deref(),
        harness: wf_harness::KnownHarness::from_name(harness.as_str()),
    };
    let profile_file = daemon
        .workforce_directory(workforce)
        .join("sandbox")
        .join(format!("{name}.json"));
    sandbox.confine(&access, environment, agent, &profile_file)
}

/// Fails when the git config of `repository`, `<wf>/git`, lacks what work under `attribution` is
/// committed with: the address, and with the principal's attribution their name.
pub fn ensure_git_identity(
    attribution: AttributionConfig,
    repository: &Path,
) -> Result<(), VcsError> {
    let git = GitCli::open(repository)?;
    match attribution {
        AttributionConfig::Agent => git.configured_email().map(|_| ()),
        AttributionConfig::Principal => git.configured_identity().map(|_| ()),
    }
}

/// The environment that says whom the commits of an agent of `principal` name: `@principal/agent`,
/// as it is named everywhere else, or whom the git config of `repository` does, as the policy says.
/// Fails for work that could not be committed ([`ensure_git_identity`]).
fn git_identity(
    state: &State,
    principal: PrincipalKey,
    agent: &AgentName,
    role: &SessionRole,
    repository: &Path,
) -> Result<Vec<(String, String)>, SessionError> {
    let attribution = state.history_config().attribution;
    match (attribution, role) {
        (AttributionConfig::Agent, SessionRole::Work) => {
            ensure_git_identity(attribution, repository)?;
        }
        (AttributionConfig::Principal, SessionRole::Work) => {
            return Ok(GitCli::open(repository)?
                .configured_identity()?
                .environment());
        }
        // They hand in no commits.
        (
            AttributionConfig::Agent,
            SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose,
        ) => {}
        (
            AttributionConfig::Principal,
            SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose,
        ) => return Ok(Vec::new()),
    }
    let handle = &state
        .member(&principal)
        .ok_or(SessionError::NotBound)?
        .handle;
    let name = format!("@{handle}/{agent}");
    Ok(["GIT_AUTHOR_NAME", "GIT_COMMITTER_NAME"]
        .map(|variable| (variable.to_string(), name.clone()))
        .into())
}

impl Daemon {
    /// What it takes to run `agent` on `item` in `role`, as the state and the machine config say:
    /// checked before a session is written, so that a session that cannot run is not started.
    pub(super) async fn setup(
        &self,
        state: &State,
        workforce: WorkforceId,
        agent: AgentName,
        item: TaskId,
        role: &SessionRole,
    ) -> Result<Setup, SessionError> {
        let principal = self.principal_of_device(state)?;
        let git_identity = git_identity(
            state,
            principal,
            &agent,
            role,
            &self.bare_repository(workforce),
        )?;
        let definition = state
            .agent(&agent, principal)
            .ok_or_else(|| SessionError::UnknownAgent(agent.clone()))?
            .clone();
        let harness = self
            .harness_command(&definition.harness)
            .ok_or_else(|| SessionError::UnknownHarness(definition.harness.clone()))?;
        let machine_config = self.machine_config()?;
        let sandbox = self
            .sandbox_of(&machine_config, workforce, &agent, &definition.harness)
            .await?;
        let environment = machine_config.environment_of(&agent);
        let target = state
            .target_of_id(item)
            .ok_or(SessionError::UnknownTask(item))?
            .to_string();
        let task_context = match state.task(item).ok_or(SessionError::UnknownTask(item))? {
            TaskEntry::Live(live) => TaskContext {
                id: item.to_base32(),
                title: live.title().to_string(),
                state: live.state().to_string(),
            },
            TaskEntry::Archived(_) => return Err(SessionError::Archived(item)),
        };
        let transcripts = self.launch.data_dir.transcripts(&workforce);
        let protocol = machine_config.acp.protocol_of(&definition.harness);
        Ok(Setup {
            workforce,
            principal,
            agent,
            item,
            role: role.clone(),
            definition,
            harness,
            sandbox,
            environment,
            git_identity,
            agent_signing: machine_config.commits.agent_signing.signing(),
            task_context,
            target,
            transcripts,
            prepare: machine_config.prepare.clone(),
            protocol,
            machine_config,
        })
    }

    /// The repository or directory `session` of `role` on `item` runs in.
    pub(super) fn session_directory(
        &self,
        workforce: WorkforceId,
        item: TaskId,
        session: SessionId,
        role: &SessionRole,
    ) -> PathBuf {
        session_directory(&self.workforce_directory(workforce), item, session, role)
    }

    /// [`Daemon::start_session`] for the principal, who often starts one right after writing the
    /// task: waits for the first fetch of its target from the origin. The dispatcher does not wait,
    /// as that would hold up other items; it starts the session once the target came. Like the
    /// dispatcher, it waits until a daemon that just started, or whose machine woke, has caught up
    /// with the other devices.
    pub(crate) async fn start_session_by_hand(
        self: &Arc<Self>,
        workforce: WorkforceId,
        loaded: &Arc<Loaded>,
        agent: AgentName,
        item: TaskId,
        role: SessionRole,
    ) -> Result<SessionId, SessionError> {
        let mut awaited_target = false;
        loop {
            // Else it may start on what another device finished while this one was off or asleep.
            if crate::caught_up(&Arc::downgrade(self), loaded)
                .await
                .is_none()
            {
                return Err(SessionError::Halted);
            }
            match self
                .start_session(workforce, loaded, agent.clone(), item, role.clone())
                .await
            {
                Err(SessionError::AwaitingTarget(target)) if !awaited_target => {
                    self.await_first_fetch(loaded, &target).await?;
                    awaited_target = true;
                }
                // It slept since.
                Err(SessionError::NotCaughtUp) => {}
                started => return started,
            }
        }
    }

    /// Starts a session of `agent` on `item`, which moves the item of a work session to `active`,
    /// and a task that sets it up ([`Daemon::set_up`]) and runs the harness. It returns once the
    /// session is in the log, without waiting for the setup. Refuses with
    /// [`SessionError::NotCaughtUp`] when the machine slept and the daemon has not caught up since,
    /// also when it slept during the start.
    pub(crate) async fn start_session(
        self: &Arc<Self>,
        workforce: WorkforceId,
        loaded: &Arc<Loaded>,
        agent: AgentName,
        item: TaskId,
        role: SessionRole,
    ) -> Result<SessionId, SessionError> {
        // A start by hand and one by the dispatcher must not both see the item, or the review
        // step, free: the state is read and the claim checked under a lock of the item and role
        // held until `SessionStarted` is written. What a
        // gone device's session claims is taken over: its session ends `LeaseExpired` first.
        let _starting = self
            .starting
            .take(item, &role)
            .ok_or_else(|| SessionError::Starting(item, role.clone()))?;
        let breaks = self.listening_breaks();
        if !loaded.catch_up.is_done(breaks) {
            return Err(SessionError::NotCaughtUp);
        }
        drop(self.starts_held.read().await);
        let state = self.snapshot(loaded).await?;
        if (loaded.removal_notice)
            .removed_by(&state, self.device())
            .is_some()
        {
            return Err(SessionError::MachineRemoved);
        }
        if role == SessionRole::Work {
            state.ensure_unblocked(item)?;
        }
        state.ensure_not_stopped(item, &role)?;
        // Its git config says whom the commits name.
        self.ensure_bare_repository(workforce, &loaded.storage)
            .await;
        let setup = self.setup(&state, workforce, agent, item, &role).await?;
        let (presence, now_ms) = self.presence_now();
        let takeover = state.claimable(item, &role, self.device(), &presence, now_ms)?;
        // What the log names as the start of the work, or as the work to review, has to be here.
        let head = match &role {
            SessionRole::Work => {
                self.head_to_start_on(workforce, loaded, &state, item)
                    .await?
            }
            SessionRole::Review {
                commit: Some(commit),
                ..
            } => {
                self.require_commit(workforce, *commit).await?;
                None
            }
            SessionRole::Review { commit: None, .. }
            | SessionRole::Supervise
            | SessionRole::Diagnose => None,
        };
        let needs_target = match &role {
            SessionRole::Work
            | SessionRole::Review {
                commit: Some(_), ..
            } => true,
            SessionRole::Review { commit: None, .. }
            | SessionRole::Supervise
            | SessionRole::Diagnose => false,
        };
        if needs_target {
            // Followed first, so that the work starts at the tip also of a target that no task
            // needed until now.
            let target = state
                .target_of_id(item)
                .ok_or(SessionError::UnknownTask(item))?;
            match self.follow_target(workforce, loaded, target).await? {
                TargetAt::Missing => return Err(SessionError::MissingTarget(target.clone())),
                TargetAt::Awaited => return Err(SessionError::AwaitingTarget(target.clone())),
                TargetAt::Tip { .. } | TargetAt::Elsewhere | TargetAt::Unrelated { .. } => {}
            }
        }
        let repository = self.bare_repository(workforce);
        let git = blocking(move || GitCli::open(&repository)).await??;

        let continues = match &role {
            SessionRole::Work => self.conversation_to_continue(&state, &setup, now_ms),
            SessionRole::Review { .. } | SessionRole::Supervise | SessionRole::Diagnose => None,
        };

        // The state it was decided on is from before the sleep.
        if self.listening_breaks() != breaks {
            return Err(SessionError::NotCaughtUp);
        }
        for session in takeover {
            self.take_over(loaded, session, &presence).await?;
        }
        let started = self
            .author(
                loaded,
                Actor::Daemon(setup.principal),
                EventBody::SessionStarted(SessionStarted {
                    agent: setup.agent.clone(),
                    task: item,
                    role: role.clone(),
                }),
            )
            .await?;
        let session = SessionId::from(started.id());
        // The item moves at once, while the repository is made and prepared in the session's task,
        // which can take a while. Under the lock of its end: a stop meanwhile either comes first,
        // and the item stays where it is, or finds it active and moves it back.
        let begun = async {
            {
                let _ending = self.ending.lock(session).await;
                let state = self.snapshot(loaded).await?;
                if let Some((item, to)) = state.start_move(session) {
                    self.move_task(loaded, setup.principal, item, to, None, Some(session))
                        .await?;
                }
            }
            std::fs::create_dir_all(&setup.transcripts).map_err(|source| SessionError::Io {
                path: setup.transcripts.clone(),
                source,
            })
        }
        .await;
        if let Err(error) = begun {
            // Once the session is in the log, a failure to begin it ends it: otherwise it would
            // hold the item and a slot until the next daemon starts.
            let interruption = self.start_failure(&error);
            if let Err(ending) = self
                .finish_session(
                    workforce,
                    loaded,
                    session,
                    SessionEnd::Interruption(interruption),
                )
                .await
            {
                tracing::warn!(
                    "could not end session {session} after it failed to start: {}",
                    crate::explain(&ending)
                );
            }
            return Err(error);
        }
        let directory = self.session_directory(workforce, item, session, &role);
        let preparation = Preparation {
            head,
            prepare: setup.prepare.clone(),
        };
        let begin = Begin::New {
            preparation,
            continues,
        };
        let run = self.run(setup, session, directory, git, begin);
        self.spawn_run(loaded, run);
        Ok(session)
    }

    /// The conversation the work session `setup` is for goes on in at `now_ms`, with its record;
    /// `None` when it starts a new one.
    fn conversation_to_continue(
        &self,
        state: &State,
        setup: &Setup,
        now_ms: u64,
    ) -> Option<Continued> {
        let agent = AgentId {
            principal: setup.principal,
            name: setup.agent.clone(),
        };
        let runs_on = RunsOn::of(&setup.definition);
        let next = NextWork {
            task: setup.item,
            agent: &agent,
            device: self.device(),
            runs_on: &runs_on,
        };
        let within = setup.machine_config.continue_within.of(&runs_on.harness);
        let mut record = None;
        let session = state.conversation_to_continue(next, within, now_ms, |previous| {
            record = AgentSessionRecord::read(&record_path(&setup.transcripts, previous));
            record.as_ref()?.past_conversation()
        })?;
        Some(Continued {
            session,
            record: record?,
        })
    }

    /// Makes the repository or directory of a new session and prepares a repository it made, so
    /// that its agent can start; a resumed session has them already. A stop meanwhile ends the
    /// preparing, and a repository that was not prepared is removed, so that the next start makes
    /// and prepares it again.
    pub(super) async fn set_up(
        &self,
        loaded: &Arc<Loaded>,
        run: &Run,
        stopped: &mut mpsc::UnboundedReceiver<Stop>,
    ) -> SetUp {
        let Begin::New { preparation, .. } = &run.begin else {
            return SetUp::Ready;
        };
        let set_up = match self.make_session_directory(loaded, run, preparation).await {
            Ok(true) => match &preparation.prepare {
                Some(prepare) => {
                    let prepared = tokio::select! {
                        biased;
                        // Sent once the session's end is written, or as the daemon halts.
                        _ = stopped.recv() => None,
                        prepared = self.prepare_repository(run, prepare) => Some(prepared),
                    };
                    if !matches!(prepared, Some(Ok(()))) {
                        let path = run.directory.clone();
                        let removed = blocking(move || remove_agent_repository(&path))
                            .await
                            .and_then(|removed| removed.map_err(SessionError::from));
                        if let Err(error) = removed {
                            tracing::warn!(
                                "could not remove the unprepared repository of session {}: {}",
                                run.session.short(),
                                crate::explain(&error)
                            );
                        }
                    }
                    prepared
                }
                None => Some(Ok(())),
            },
            Ok(false) => Some(Ok(())),
            Err(error) => Some(Err(error)),
        };
        match set_up {
            Some(Ok(())) => {
                tracing::info!(
                    "session {}: {} started on task {}{}",
                    run.session.short(),
                    run.agent,
                    run.item.short(),
                    run.isolation()
                );
                SetUp::Ready
            }
            None => SetUp::Stopped,
            Some(Err(error)) => {
                tracing::warn!(
                    "session {}: could not be set up: {}",
                    run.session.short(),
                    crate::explain(&error)
                );
                SetUp::Failed(self.start_failure(&error))
            }
        }
    }

    /// How a session ends that failed to start with `error`.
    fn start_failure(&self, error: &SessionError) -> Interruption {
        if self.faults.note_space("the start of a session", error) {
            Interruption::MachineFault(MachineFault::NoSpace)
        } else {
            Interruption::Failed {
                because: format!("the daemon could not set it up: {}", crate::explain(error)),
            }
        }
    }

    /// Makes what a new session runs in: for a work session, a repository of the agent's own with
    /// the branch of the item checked out, unless an earlier session on the item left one; for a
    /// review session, a repository of the same kind with the commit under review checked out, or
    /// an empty directory when it was submitted without commits; for a supervise or diagnose
    /// session, an empty directory. Says whether it made a repository, which the prepare command
    /// prepares once, before the first session in it.
    async fn make_session_directory(
        &self,
        loaded: &Arc<Loaded>,
        run: &Run,
        preparation: &Preparation,
    ) -> Result<bool, SessionError> {
        let directory = &run.directory;
        let made = match &run.role {
            // The branch is the claim's to move, so only once the claim is written. The lock is
            // taken in the blocking job, so that it is held as long as git runs, also when the
            // session is stopped meanwhile.
            SessionRole::Work => {
                let (path, item, head) = (directory.clone(), run.item, preparation.head);
                let (branch, target, git) =
                    (run.branch.clone(), run.target.clone(), run.git.clone());
                let loaded = Arc::clone(loaded);
                blocking(move || {
                    let _writing = loaded.task_refs.blocking_lock();
                    if let Some(head) = head {
                        git.bring_task_branch_to(item, head)?;
                    }
                    let commit = git.starting_commit(item, &target)?;
                    let made = git.create_agent_repository(&path, &branch, commit)?;
                    git.ensure_task_branch(item, commit)?;
                    Ok::<_, VcsError>(made)
                })
                .await??
            }
            SessionRole::Review {
                commit: Some(commit),
                ..
            } => {
                let (path, git, commit) = (directory.clone(), run.git.clone(), *commit);
                blocking(move || git.create_review_repository(&path, commit)).await??;
                true
            }
            SessionRole::Review { commit: None, .. }
            | SessionRole::Supervise
            | SessionRole::Diagnose => {
                std::fs::create_dir_all(directory).map_err(|source| SessionError::Io {
                    path: directory.clone(),
                    source,
                })?;
                false
            }
        };
        Ok(made)
    }

    /// The session as its task runs it.
    pub(super) fn run(
        self: &Arc<Self>,
        setup: Setup,
        session: SessionId,
        directory: PathBuf,
        git: GitCli,
        begin: Begin,
    ) -> Run {
        let Setup {
            workforce,
            principal: _,
            agent,
            item,
            role,
            definition,
            harness,
            sandbox,
            environment,
            git_identity,
            agent_signing,
            task_context,
            target,
            transcripts,
            prepare: _,
            protocol,
            machine_config,
        } = setup;
        let mut git_environment = agent_signing.environment();
        git_environment.extend(git_identity);
        let protocol = match &begin {
            Begin::New { .. } => protocol,
            Begin::Resume(record) => record.protocol_up_to(protocol),
        };
        let autonomy = definition.autonomy;
        let deciding = Arc::new(Deciding {
            held: Arc::clone(&self.held),
            workforce,
            item,
            session,
            machine_config: self.launch.machine_config.clone(),
            notifications: Arc::clone(&self.notifications),
            agents: crate::judges::WorkforceJudges {
                daemon: Arc::downgrade(self),
                workforce,
            },
            context: DeciderRequest {
                header: Default::default(),
                workforce: workforce.to_base32(),
                item: task_context,
                session: session.to_base32(),
                agent: AgentContext {
                    name: agent.to_string(),
                    capabilities: definition
                        .capabilities
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                },
                directory: directory.clone(),
                asked: Asked::Tool(PermissionRequest {
                    kind: None,
                    title: String::new(),
                    input: None,
                }),
                guidance: None,
            },
        });
        // What an agent is allowed is bounded by its sandbox, and a domain widens that bound, so
        // `allow` does not answer for one.
        let domains = match (&sandbox, autonomy.permissions) {
            (Sandbox::Nono(_), PermissionMode::Allow | PermissionMode::Ask) => {
                let deciding = Arc::clone(&deciding);
                Some(DomainAnswers::new(Box::new(move |domain| {
                    let deciding = Arc::clone(&deciding);
                    Box::pin(async move { deciding.decide_on(Asked::Domain(domain)).await })
                })))
            }
            (Sandbox::Nono(_), PermissionMode::Deny) | (Sandbox::Off | Sandbox::External, _) => {
                None
            }
        };
        let permissions: Arc<dyn Permissions> = match sandbox.permissions(autonomy.permissions) {
            PermissionMode::Allow => Arc::new(Permission::Allow),
            PermissionMode::Deny => Arc::new(Permission::Deny),
            PermissionMode::Ask => deciding,
        };
        Run {
            workforce,
            session,
            item,
            role,
            agent,
            harness: definition.harness.clone(),
            command: harness,
            model: definition.model.clone(),
            directory,
            transcript: self.launch.data_dir.transcript(&workforce, session),
            agent_session: super::resume::record_path(&transcripts, session),
            begin,
            branch: task_branch(item),
            target,
            git,
            nudges: autonomy.nudges,
            park_timeout: autonomy.park_timeout,
            max_duration: autonomy.max_duration,
            background_limit: autonomy.background_limit,
            permissions,
            domains,
            sandbox,
            git_environment,
            environment,
            autonomy_permissions: autonomy.permissions,
            protocol,
            machine_config,
        }
    }

    /// Starts the task that runs the harness of a session.
    pub(super) fn spawn_run(self: &Arc<Self>, loaded: &Arc<Loaded>, run: Run) {
        let (stop, stopped) = mpsc::unbounded_channel();
        self.runners.add(run.session, stop);
        let task = crate::spawn(run_session(
            Arc::clone(self),
            Arc::clone(loaded),
            run,
            stopped,
        ));
        self.runners.track(task);
    }
}

/// What it takes to run an agent on an item, before there is a session.
pub(super) struct Setup {
    pub(super) workforce: WorkforceId,
    pub(super) principal: PrincipalKey,
    pub(super) agent: AgentName,
    pub(super) item: TaskId,
    pub(super) role: SessionRole,
    pub(super) definition: AgentDefinition,
    pub(super) harness: AcpAgentConfig,
    pub(super) sandbox: Sandbox,
    pub(super) environment: EnvironmentConfig,
    /// The environment that says whom the agent's commits name.
    pub(super) git_identity: Vec<(String, String)>,
    pub(super) agent_signing: wf_vcs::CommitSigning,
    pub(super) task_context: TaskContext,
    pub(super) target: String,
    pub(super) transcripts: PathBuf,
    /// What prepares a repository made for the session, as the machine config says.
    pub(super) prepare: Option<PrepareConfig>,
    /// The highest version of ACP to speak to the harness, as the machine config says for it.
    pub(super) protocol: wf_harness::Protocol,
    pub(super) machine_config: MachineConfig,
}

#[cfg(test)]
mod tests {
    use wf_core::testing::*;

    use super::super::testing::Scene;
    use super::*;

    #[tokio::test]
    async fn a_start_that_the_machine_sleeps_in_starts_nothing() {
        let mut scene = Scene::new().await;
        scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = scene.write(0, founder, create("fix")).await.id().into();
        crate::caught_up(&Arc::downgrade(&scene.daemon), &scene.loaded).await;

        let held = scene.daemon.hold_starts().await;
        let mut start = std::pin::pin!(scene.daemon.start_session(
            scene.fixture.workforce(),
            &scene.loaded,
            AgentName::new("coder").unwrap(),
            item,
            SessionRole::Work,
        ));
        tokio::select! {
            biased;
            started = &mut start => panic!("the start is held: {started:?}"),
            () = tokio::task::yield_now() => {}
        }
        scene.daemon.slept(std::time::Duration::from_secs(60 * 60));
        drop(held);

        let started = start.await;
        assert!(
            matches!(started, Err(SessionError::NotCaughtUp)),
            "{started:?}"
        );
        assert_eq!(scene.state().await.sessions().count(), 0);
    }
}
