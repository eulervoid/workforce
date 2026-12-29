//! Runs sessions end to end: a real daemon in this process, a real git repository, the real `wf`
//! binary for the commands, and a scripted agent in place of a harness.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::instrument::WithSubscriber;
use wf_core::event::{CheckOutcome, CheckStage, EventBody};
use wf_core::id::WorkforceId;
use wf_core::lifecycle::{AfterStop, PullRequestState};
use wf_core::name::HarnessName;
use wf_core::session::{CommitId, EndReason, Verdict};
use wf_core::testing::{
    count_time, count_usage, create, end_session, into_target, start_session as session_started,
    verdict,
};
use wf_core::usage::{ToolTime, Usage};
use wf_daemon::{Daemon, Intervals, Launch};
use wf_harness::AcpAgentConfig;
use wf_net::Network;
use wf_vcs::testing::{FakeForge, git_in, init_repository, set_identity};

mod common;

use common::terminal::AtTerminal;
use common::{
    BackgroundDaemon, DaemonLog, HOLDING_SANDBOX, LOG_TAIL, Sandbox, comments, fake_agent, output,
    short, write_nono,
};

/// A workforce in a git repository, a daemon, and agents that follow their scripts.
struct World {
    wf: Sandbox,
    /// None only between [`World::halt`] and [`World::start_again`].
    daemon: Option<Arc<Daemon>>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    /// The script of each harness.
    scripts: BTreeMap<String, PathBuf>,
    /// How the fake agents offer to reopen a session: `resume`, `load` or not at all.
    reopens: &'static str,
    intervals: Intervals,
    log: DaemonLog,
}

/// The fake agents run without a sandbox, so what they are allowed to do is asked.
const SANDBOX_OFF: &str = "[sandbox]\nkind = \"off\"\n\n";

impl World {
    /// One agent `coder` that follows `script`.
    async fn new(script: &str) -> Self {
        Self::agents(&[("coder", script)]).await
    }

    /// One agent `coder` that follows `script`, whose commits during its turn the daemon copies
    /// often: nothing tells the daemon of them, so it finds them only when it looks.
    async fn importing_often(script: &str) -> Self {
        let mut setup = Self::without_daemon(&[("coder", script)]);
        setup.intervals.import_commits = Duration::from_millis(100);
        setup.start_daemon().await
    }

    async fn agents(agents: &[(&str, &str)]) -> Self {
        Self::without_daemon(agents).start_daemon().await
    }

    fn without_daemon(agents: &[(&str, &str)]) -> WorldSetup {
        let wf = Sandbox::new();
        init_repository(&wf.repository);
        wf.run(&["init", "--name", "demo"]);
        let policy = wf.run(&["policy", "show"]);
        let path = wf.root.path().join("unreviewed-policy.toml");
        std::fs::write(
            &path,
            policy.replace("review = \"manual\"\n", "review = \"none\"\n"),
        )
        .unwrap();
        wf.run(&["policy", "apply", path.to_str().unwrap()]);
        // As the principal commits the workforce file and pushes it to the target. No daemon
        // runs yet to be told; the one started next finds the push as it starts.
        git_in(&wf.repository, &["add", ".workforce.toml"]);
        git_in(&wf.repository, &["commit", "--quiet", "-m", "workforce"]);
        git_in(&wf.repository, &["push", "--quiet"]);
        Self::with_agents(wf, agents)
    }

    /// The agents of a workforce that `wf` has founded, each with its script.
    fn with_agents(wf: Sandbox, agents: &[(&str, &str)]) -> WorldSetup {
        let mut scripts = BTreeMap::new();
        for (name, script) in agents {
            let path = wf.root.path().join(format!("script-{name}.txt"));
            std::fs::write(&path, script).unwrap();
            let harness = format!("fake-{name}");
            wf.run(&[
                "agent",
                "add",
                name,
                "--harness",
                &harness,
                "--harness-unknown-here",
            ]);
            scripts.insert(harness, path);
        }
        let machine_config = machine_config_of(&wf);
        std::fs::create_dir_all(machine_config.parent().unwrap()).unwrap();
        std::fs::write(machine_config, SANDBOX_OFF).unwrap();
        WorldSetup {
            wf,
            scripts,
            reopens: "resume",
            intervals: Intervals::default(),
            log: DaemonLog::default(),
        }
    }

    fn daemon(&self) -> &Daemon {
        self.daemon.as_ref().expect("a daemon")
    }

    /// Stops the daemon as `wf daemon stop` does and starts another on the same data.
    async fn restart(&mut self) {
        self.halt().await;
        self.start_again().await;
    }

    /// Stops the daemon as `wf daemon stop` does, leaving its sessions live, and waits until it
    /// has let go of the store, as its process does when it exits.
    async fn halt(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let halted = self.daemon.take().expect("a daemon");
        halted.halt().await;
        drop(halted);
        let (_, workforce) = wf_cli::workspace::require_workforce(&self.wf.repository).unwrap();
        let store = wf_daemon::DataDir::new(self.wf.data.join("workforce")).store(&workforce);
        let deadline = Instant::now() + WAIT_LIMIT;
        loop {
            let store = store.clone();
            match tokio::task::spawn_blocking(move || wf_store::RedbStore::open(store).map(drop))
                .await
                .unwrap()
            {
                Ok(()) => break,
                Err(wf_store::StoreError::Locked) if Instant::now() < deadline => {}
                Err(error) => panic!("the stopped daemon keeps the store: {error}"),
            }
        }
    }

    /// Starts a daemon on the same data again, after [`World::halt`].
    async fn start_again(&mut self) {
        let (daemon, shutdown) = start_daemon(
            &self.wf,
            &self.scripts,
            self.reopens,
            self.intervals,
            &self.log,
        )
        .await;
        self.daemon = Some(daemon);
        self.shutdown = Some(shutdown);
    }

    /// wf's bare repository of the workforce, where the daemon merges.
    fn bare(&self) -> PathBuf {
        let (_, workforce) = wf_cli::workspace::require_workforce(&self.wf.repository).unwrap();
        wf_vcs::bare_repository(
            &wf_daemon::DataDir::new(self.wf.data.join("workforce")).workforce(&workforce),
        )
    }

    /// Brings merged work into the principal's checkout, as the principal does with `git pull`.
    fn pull(&self) {
        git_in(&self.wf.repository, &["pull", "--quiet", "--ff-only"]);
    }

    /// Commits `text` as `name` in the principal's checkout and pushes it to the target.
    fn push_file(&self, name: &str, text: &str, message: &str) {
        let repository = &self.wf.repository;
        std::fs::write(repository.join(name), text).unwrap();
        git_in(repository, &["add", name]);
        git_in(repository, &["commit", "--quiet", "-m", message]);
        self.push();
    }

    /// Pushes the principal's checkout to the target and tells the daemon, as `wf` does after
    /// its own pushes, so the daemon writes the push at once instead of finding it on its next look.
    fn push(&self) {
        git_in(&self.wf.repository, &["push", "--quiet"]);
        self.tell_of_push();
    }

    /// Makes the branch `name` at `start`, with a commit on top that adds `<name>.txt`, and pushes
    /// it to wf's repository as a target; the checkout goes back to `main`. Returns the commit.
    fn push_target(&self, name: &str, start: &str) -> String {
        let repository = &self.wf.repository;
        git_in(repository, &["checkout", "--quiet", "-B", name, start]);
        let file = format!("{name}.txt");
        let path = repository.join(&file);
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        std::fs::write(&path, text + "line\n").unwrap();
        git_in(repository, &["add", &file]);
        git_in(repository, &["commit", "--quiet", "-m", name]);
        git_in(repository, &["push", "--quiet", "wf", name]);
        let commit = git_in(repository, &["rev-parse", "HEAD"]);
        git_in(repository, &["checkout", "--quiet", "main"]);
        self.tell_of_push();
        commit
    }

    /// A task whose work goes into `target`, whether or not there is such a branch, which `wf task
    /// add` refuses.
    fn add_into(&self, target: &str, title: &str) -> String {
        let (mut client, workforce) = self.principal_client();
        client
            .author(workforce, into_target(create(title), target))
            .unwrap()
            .id()
            .to_string()
    }

    fn tell_of_push(&self) {
        let (mut client, workforce) = self.principal_client();
        client.target_pushed(workforce).unwrap();
    }

    fn principal_client(&self) -> (wf_daemon::client::DaemonClient, WorkforceId) {
        let socket = self.wf.root.path().join("run/workforce/daemon.sock");
        let (_, workforce) = wf_cli::workspace::require_workforce(&self.wf.repository).unwrap();
        let token = wf_daemon::DataDir::new(self.wf.data.join("workforce")).read_principal_token();
        let client = wf_daemon::client::DaemonClient::connect(&socket, token)
            .unwrap()
            .expect("a daemon");
        (client, workforce)
    }

    fn transcript(&self, item: &str) -> String {
        self.wf
            .run(&["session", "watch", short(item), "--no-follow"])
    }

    /// Writes the machine config of the daemon: `text`, with the fake agents unsandboxed.
    fn machine_config(&self, text: &str) {
        self.replace_machine_config(&format!("{SANDBOX_OFF}{text}"));
    }

    /// Makes `text` the whole machine config in one step: the daemon reads it at any time, and
    /// one that is emptied first and then written would for a moment have no sandbox.
    fn replace_machine_config(&self, text: &str) {
        let machine_config = machine_config_of(&self.wf);
        let staged = machine_config.with_extension("staged");
        std::fs::write(&staged, text).unwrap();
        std::fs::rename(&staged, machine_config).unwrap();
    }

    /// Runs agents and checks in a stand-in for nono that first runs `before` and then holds, with
    /// `more` in the machine config.
    fn in_nono(&self, before: &str, more: &str) {
        write_nono(
            &self.wf.bin,
            &format!("{before}{HOLDING_SANDBOX}exec \"$@\"\n"),
        );
        // The daemon of these tests installs no `wf`, which runs as the probe.
        let bin = self.wf.data.join("workforce/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let _ = std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_wf"), bin.join("wf"));
        self.replace_machine_config(&format!("[sandbox]\nkind = \"nono\"\n{more}"));
    }

    /// Writes the nono profile `name` of the principal.
    fn nono_profile(&self, name: &str, text: &str) {
        let profiles = self.wf.root.path().join(".config/nono/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join(format!("{name}.json")), text).unwrap();
    }

    /// Sets a notify command that appends `kind|item|what` to a file, and returns the file.
    fn notify_to_file(&self) -> PathBuf {
        let told = self.wf.root.path().join("told.txt");
        self.machine_config(&format!(
            "[notify]\ncommand = ['sh', '-c', 'printf \"%s|%s|%s\\n\" \"$1\" \"$2\" \"$3\" >> \"$0\"', '{}', '{{kind}}', '{{item}}', '{{what}}']\n",
            told.display()
        ));
        told
    }

    fn wf(&self, args: &[&str]) -> Value {
        self.wf.json(args)
    }

    fn item(&self, id: &str) -> Value {
        self.wf(&["task", "show", short(id)])
    }

    fn sessions(&self) -> Vec<Value> {
        self.wf(&["session", "list"]).as_array().unwrap().clone()
    }

    /// Lets the dispatcher start `agent`, in the role `role` alone, one session at a time.
    fn automate(&self, agent: &str, role: &str) {
        self.wf
            .run(&["agent", "edit", agent, "--start", "auto", "--role", role]);
    }

    /// Waits until the bare repository has no item branches: the refs pass removes those of
    /// finished items after the event that finishes them.
    async fn no_task_branches(&self) {
        self.wait("the item branches to go", |world| {
            git_in(&world.bare(), &["branch", "--list", "wf/*"]).is_empty()
        })
        .await;
    }

    /// Waits for a dispatcher pass that starts after everything written before this call: makes
    /// `wake`, a change to the log that starts nothing itself, and waits for a pass logged after
    /// it to end. What the earlier writes would have the dispatcher start has started by then. A
    /// wake for an earlier write may still be pending at the call, so `wake` is not the change
    /// under test, or the pass that ends could have read the log without it.
    async fn dispatched(&self, wake: impl FnOnce(&World)) {
        let offset = self.log.len();
        wake(self);
        self.wait("the dispatcher to pass over the change", |world| {
            world
                .log
                .after(offset)
                .split_once("dispatching: the log changed")
                .is_some_and(|(_, pass)| pass.contains("dispatched: waiting for a change"))
        })
        .await;
    }

    /// Waits until `condition` holds. The 20s are for a daemon that starts a session while the rest
    /// of the suite loads the machine (about 1s alone); the polls count against them.
    /// They are for one step: a session and the merge after it, with its checks, get a wait each.
    /// What timed out is said last, as a failed check quotes only the end of the output.
    async fn wait(&self, what: &str, condition: impl Fn(&World) -> bool) {
        let waited = poll_until(what, WAIT_LIMITS, || condition(self).then_some(())).await;
        if let Err(timed_out) = waited {
            panic!(
                "{}\nthe end of the daemon log:\n{}\n{timed_out}",
                self.sessions_report(),
                self.log.tail(LOG_TAIL)
            );
        }
    }

    /// The sessions and their transcripts, for a wait that timed out. A command that does not
    /// finish is named in place of what it would have told, so it does not hide what timed out.
    fn sessions_report(&self) -> String {
        let sessions = match common::poll(POLL_LIMIT, || self.sessions()) {
            Ok(sessions) => sessions,
            Err(unfinished) => return unfinished.to_string(),
        };
        let mut report = format!("{sessions:#?}");
        for session in &sessions {
            let mut command = self.wf.command(&[
                "session",
                "watch",
                short(session["id"].as_str().unwrap()),
                "--no-follow",
            ]);
            report.push('\n');
            match common::finish_within(&mut command, POLL_LIMIT) {
                Ok(output) => report.push_str(&String::from_utf8_lossy(&output.stdout)),
                Err(unfinished) => report.push_str(&unfinished.to_string()),
            }
        }
        report
    }

    /// Waits until the sessions so far, oldest first, ended as `ended` says, each as [`statuses`]
    /// has it. A flow of several sessions waits for each in turn, as each is a step of its own.
    async fn sessions_ended(&self, ended: &[&str]) {
        self.wait(&format!("the sessions to be {ended:?}"), |world| {
            let now = statuses(world);
            now.len() >= ended.len() && now.iter().zip(ended).all(|(now, ended)| now == ended)
        })
        .await;
    }

    /// Waits until the only session is not live any more and returns it. The daemon moves the
    /// item before it writes the end, so the item is where the end leaves it by then. A merge
    /// comes after, and so does what the session's task does as it stops the harness: the agent's
    /// last words, its token and its requests going; a test waits for those itself.
    async fn ended_session(&self) -> Value {
        let mut sessions = Vec::new();
        let ended = poll_until("the session to end", WAIT_LIMITS, || {
            sessions = self.sessions();
            sessions
                .first()
                .filter(|session| session["status"] != "live" && session["status"] != "parked")
                .cloned()
        })
        .await;
        ended.unwrap_or_else(|timed_out| {
            panic!(
                "the sessions at the last poll that finished: {sessions:?}\n\
                 the end of the daemon log:\n{}\n{timed_out}",
                self.log.tail(LOG_TAIL)
            )
        })
    }
}

/// Polls until `poll` returns something, for up to `limits.wait`. A poll with a command that takes
/// longer than `limits.poll` counts against the wait and is tried again, so a machine that stalls
/// for a moment fails no wait that has time left. The error says what was waited for and which
/// polls did not finish.
async fn poll_until<T>(
    what: &str,
    limits: WaitLimits,
    mut poll: impl FnMut() -> Option<T>,
) -> Result<T, String> {
    let deadline = Instant::now() + limits.wait;
    let mut unfinished = Vec::new();
    while Instant::now() < deadline {
        match common::poll(limits.poll, &mut poll) {
            Ok(Some(reached)) => return Ok(reached),
            Ok(None) => {}
            Err(command) => unfinished.push(command),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut message = format!("timed out after {:?} waiting for {what}", limits.wait);
    if !unfinished.is_empty() {
        message.push_str("; these polls did not finish:");
        for command in &unfinished {
            message.push_str(&format!("\n  {command}"));
        }
    }
    Err(message)
}

#[derive(Clone, Copy)]
struct WaitLimits {
    /// How long the whole wait may take. A poll that starts within it may end after it.
    wait: Duration,
    /// How long one command inside a poll may take.
    poll: Duration,
}

/// How long a wait for the daemon may take. It only ends a wait for what never comes: a session takes
/// more than 20 s on GitHub's macOS runners, where starting a process is slow.
const WAIT_LIMIT: Duration = Duration::from_secs(60);
/// How long one `wf` run inside a wait may take.
const POLL_LIMIT: Duration = Duration::from_secs(10);
const WAIT_LIMITS: WaitLimits = WaitLimits {
    wait: WAIT_LIMIT,
    poll: POLL_LIMIT,
};

struct WorldSetup {
    wf: Sandbox,
    /// The script of each harness.
    scripts: BTreeMap<String, PathBuf>,
    reopens: &'static str,
    intervals: Intervals,
    log: DaemonLog,
}

/// The machine config of the daemon, in a directory of its own as anywhere: the whole directory is
/// kept from agents.
fn machine_config_of(wf: &Sandbox) -> PathBuf {
    wf.root.path().join("config/workforce/config.toml")
}

impl WorldSetup {
    async fn start_daemon(self) -> World {
        let (daemon, shutdown) = start_daemon(
            &self.wf,
            &self.scripts,
            self.reopens,
            self.intervals,
            &self.log,
        )
        .await;
        World {
            wf: self.wf,
            daemon: Some(daemon),
            shutdown: Some(shutdown),
            scripts: self.scripts,
            reopens: self.reopens,
            intervals: self.intervals,
            log: self.log,
        }
    }
}

/// Starts a daemon whose harnesses are the fake agent following `scripts`, and serves it, logging
/// to `log`.
async fn start_daemon(
    wf: &Sandbox,
    scripts: &BTreeMap<String, PathBuf>,
    reopens: &str,
    intervals: Intervals,
    log: &DaemonLog,
) -> (Arc<Daemon>, tokio::sync::oneshot::Sender<()>) {
    let data = wf_daemon::DataDir::new(wf.data.join("workforce"));
    let device = data.device().unwrap().unwrap();
    let mut harnesses = BTreeMap::new();
    for (harness, script) in scripts {
        harnesses.insert(
            HarnessName::new(harness).unwrap(),
            AcpAgentConfig::new(fake_agent())
                .env("FAKE_AGENT_SCRIPT", script.to_string_lossy())
                .env("WF_BIN", env!("CARGO_BIN_EXE_wf"))
                .env("XDG_DATA_HOME", wf.data.to_string_lossy())
                .env("USER", "ada")
                .env("FAKE_AGENT_REOPENS", reopens),
        );
    }
    let socket = wf.root.path().join("run/workforce/daemon.sock");
    let dispatch = log.dispatch();
    let daemon = Daemon::start(
        Launch {
            data_dir: data.clone(),
            socket: socket.clone(),
            network: Network::Direct,
            harnesses,
            machine_config: Some(machine_config_of(wf)),
            // A fresh copy of a binary is slow to start the first time on macOS, and the
            // fake agent runs `$WF_BIN`.
            wf_binary: None,
            machine: wf_nono::Machine::below(wf.root.path(), wf.bin.clone().into()),
            intervals,
        },
        device,
    )
    .with_subscriber(dispatch.clone())
    .await
    .unwrap();
    let (shutdown, signal) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(
        Arc::clone(&daemon)
            .serve(async {
                let _ = signal.await;
            })
            .with_subscriber(dispatch),
    );
    for _ in 0..200 {
        if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
            return (daemon, shutdown);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the daemon did not start");
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        let _ = &self.daemon;
    }
}

/// Has the config of `repository` sign commits, with a stand-in for ssh-keygen in `directory` that
/// writes a signature beside the data it gets.
fn sign_commits(directory: &Path, repository: &Path) {
    let signer = directory.join("fake-sign");
    std::fs::write(
        &signer,
        "#!/bin/sh\nfor last; do :; done\necho 'fake signature' > \"$last.sig\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&signer, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    for (key, value) in [
        ("commit.gpgsign", "true"),
        ("gpg.format", "ssh"),
        ("user.signingkey", "key::ssh-ed25519 AAAAfake"),
        ("gpg.ssh.program", signer.to_str().unwrap()),
    ] {
        git_in(repository, &["config", key, value]);
    }
}

fn start_session(world: &World, item: &str) -> String {
    let started = world.wf(&["session", "start", short(item), "--agent", "coder"]);
    started["session"].as_str().unwrap().to_string()
}

/// Starts a session on `item` and waits until its agent runs: the start returns before the daemon
/// has made the agent's repository, and its agent starts only then.
async fn start_agent(world: &World, item: &str) -> String {
    let session = start_session(world, item);
    let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
    let transcript = wf_daemon::DataDir::new(world.wf.data.join("workforce"))
        .transcript(&workforce, session.parse().unwrap());
    world
        .wait("the agent to start", |_| transcript.exists())
        .await;
    session
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_start_uses_the_policy_agent_unless_overridden() {
    let world = World::agents(&[("coder", "say default\n"), ("other", "say override\n")]).await;
    let item = world.wf.add(&["--title", "Default agent"]);
    let error = world.wf.fail(&["session", "start", short(&item)]);
    assert!(error.contains("default_agent"), "{error}");
    assert!(world.sessions().is_empty());

    let policy = world.wf.run(&["policy", "show"]);
    let path = world.wf.root.path().join("policy.toml");
    std::fs::write(&path, format!("default_agent = \"coder\"\n{policy}")).unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
    let started = world.wf(&["session", "start", short(&item)]);
    let session = world.wf(&["session", "show", started["session"].as_str().unwrap()]);
    assert!(
        session["agent"].as_str().unwrap().contains("coder"),
        "{session}"
    );

    let other_item = world.wf.add(&["--title", "Override agent"]);
    let started = world.wf(&["session", "start", short(&other_item), "-a", "other"]);
    let session = world.wf(&["session", "show", started["session"].as_str().unwrap()]);
    assert!(
        session["agent"].as_str().unwrap().contains("other"),
        "{session}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn starting_a_session_pushes_the_commits_wfs_repository_lacks() {
    let world = World::new("say hello\n").await;
    let repository = &world.wf.repository;
    let commit = |name: &str| {
        std::fs::write(repository.join(name), "own\n").unwrap();
        git_in(repository, &["add", name]);
        git_in(repository, &["commit", "--quiet", "-m", name]);
        git_in(repository, &["rev-parse", "main"])
    };
    let stderr = |args: &[&str]| {
        let output = common::output(&mut world.wf.command(args));
        assert!(output.status.success(), "wf {args:?} failed");
        String::from_utf8(output.stderr).unwrap()
    };
    // `item add` pushes as well; the demo of the checkout and wf's repository shows it.
    let item = world.wf.add(&["--title", "Started"]);
    commit("one.txt");
    let second = commit("two.txt");
    assert_eq!(
        stderr(&["session", "start", short(&item), "--agent", "coder"]),
        "main: pushed 2 commits to wf\n"
    );
    assert_eq!(git_in(&world.bare(), &["rev-parse", "main"]), second);
    let moved = format!("main moved to {second}");
    world
        .wait("the daemon to write the push", |world| {
            world.wf.run(&["log"]).contains(&moved)
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_shows_the_model_it_runs_with() {
    let world = World::new("say hello\nhang\n").await;
    let default = world.wf.add(&["--title", "Default model"]);
    let default_session = start_session(&world, &default);
    world.wf.run(&["agent", "edit", "coder", "--model", "deep"]);
    let chosen = world.wf.add(&["--title", "Chosen model"]);
    let chosen_session = start_session(&world, &chosen);
    world
        .wait("both sessions to report their model", |world| {
            world
                .sessions()
                .iter()
                .all(|session| !session["model"].is_null())
        })
        .await;
    assert_eq!(
        world.wf(&["session", "show", &default_session])["model"],
        "fast"
    );
    assert_eq!(
        world.wf(&["session", "show", &chosen_session])["model"],
        "deep"
    );
    let list = world.wf.run(&["session", "list"]);
    assert!(list.contains("MODEL") && list.contains("deep"), "{list}");
}

/// Waits a few seconds for `child` to exit and kills it, naming what it was waited for, if it does not.
async fn wait_for_exit(child: &mut std::process::Child, what: &str) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("timed out after 10s waiting for {what} to exit");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn interrupting_start_watch_detaches_without_stopping_the_agent() {
    use std::process::Stdio;

    let world = World::new(
        "say watching\nsh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done\nwf work release --note finished\n",
    ).await;
    let item = world.wf.add(&["--title", "Keep running after detach"]);
    let error = world.wf.fail(&[
        "session",
        "start",
        short(&item),
        "-a",
        "coder",
        "--watch",
        "--raw",
        "--json",
    ]);
    assert!(error.contains("--json"), "{error}");
    assert!(
        world.sessions().is_empty(),
        "JSON rejection must not start a session"
    );

    let output_path = world.wf.root.path().join("watch.txt");
    let mut watcher_command = world.wf.command(&[
        "session",
        "start",
        short(&item),
        "-a",
        "coder",
        "--watch",
        "--raw",
    ]);
    // A watcher started from a background shell inherits SIGINT as ignored and the interrupt would
    // never end it; the test sets the disposition so that the interrupt means what it says.
    unsafe {
        use std::os::unix::process::CommandExt;
        watcher_command.pre_exec(|| {
            if libc::signal(libc::SIGINT, libc::SIG_DFL) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut watcher = common::KillOnDrop(
        watcher_command
            .stdout(Stdio::from(std::fs::File::create(&output_path).unwrap()))
            .spawn()
            .unwrap(),
    );
    world
        .wait("watch output", |_| {
            std::fs::read_to_string(&output_path)
                .unwrap()
                .contains("watching")
        })
        .await;
    assert!(
        Command::new("/bin/kill")
            .args(["-INT", &watcher.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    let status = wait_for_exit(&mut watcher, "the interrupted `wf session start --watch`").await;
    assert!(
        !status.success(),
        "the interrupt must end the watch: {status}"
    );
    assert_eq!(world.sessions()[0]["status"], "live");
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "released", "{ended}");
    let mut completed_watch = common::KillOnDrop(
        world
            .wf
            .command(&["session", "watch", short(&item)])
            .stdout(Stdio::from(std::fs::File::create(&output_path).unwrap()))
            .spawn()
            .unwrap(),
    );
    let status = wait_for_exit(
        &mut completed_watch,
        "`wf session watch` to drain the ended session",
    )
    .await;
    assert!(status.success(), "{status}");
    let transcript = std::fs::read_to_string(&output_path).unwrap();
    assert!(
        transcript.contains("finished"),
        "the detached agent must continue: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn submitted_work_without_review_is_merged_and_the_item_is_done() {
    let script = "\
say hello
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
sh git rev-parse HEAD > \"$XDG_DATA_HOME/committed\"
wf comment {item} \"wrote the file\" --step 1 --done
wf work submit --note \"all done\"
";
    let world = World::new(script).await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--body", "- [ ] write the file"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let committed = std::fs::read_to_string(world.wf.data.join("committed")).unwrap();
    assert_eq!(
        session["commit"].as_str().unwrap(),
        committed.trim(),
        "a branch that has the target already is not rewritten"
    );
    // The merge task merges after the session has ended.
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let moves: Vec<String> = world
        .wf(&["log"])
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["kind"] == "TaskMoved")
        .map(|event| event["summary"].as_str().unwrap().to_string())
        .collect();
    let for_session = format!("for session {}", short(session["id"].as_str().unwrap()));
    let states: Vec<&str> = moves
        .iter()
        .map(|summary| {
            let state = summary
                .strip_suffix(&format!(" {for_session}"))
                .unwrap_or_else(|| panic!("each move is for the session: {moves:?}"));
            state.rsplit(" -> ").next().unwrap()
        })
        .collect();
    assert_eq!(
        states,
        ["active", "review", "done"],
        "the start, the end and the merge move the item: {moves:?}"
    );

    let log = world.wf(&["log"]);
    let ended = log
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["kind"] == "SessionEnded")
        .unwrap();
    assert_eq!(ended["title"], "Add hello");
    let outcome = &ended["outcome"]["session_ended"];
    assert_eq!(outcome["reason"], "submitted", "{ended}");
    assert_eq!(outcome["commit"], session["commit"]);
    assert_eq!(outcome["because"], "all done");

    let shown = world.item(&item);
    assert_eq!(
        (&shown["stats"]["sessions"], &shown["stats"]["submissions"]),
        (&1.into(), &1.into())
    );
    assert!(shown["stats"]["lead_ms"].is_u64(), "{}", shown["stats"]);
    let stats = world.wf(&["stats"]);
    assert_eq!(stats["tasks"][0]["id"], shown["id"], "{stats}");
    assert_eq!(stats["tasks"][0]["submissions"], 1);
    let notes = comments(&shown);
    let notes = notes.as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|note| note["step"]["number"] == 1 && note["text"] == "wrote the file")
    );
    assert!(
        notes
            .iter()
            .any(|note| note["kind"] == "comment" && note["text"] == "all done")
    );
    let steps: Vec<bool> = shown["body"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["kind"] == "step")
        .map(|part| part["done"].as_bool().unwrap())
        .collect();
    assert_eq!(steps, [true]);

    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("working on task"), "{transcript}");
    assert!(transcript.contains("hello"), "{transcript}");
    assert!(
        transcript.contains("finished") && !transcript.contains("stopped"),
        "an agent that submits finishes its turn: {transcript}"
    );

    let repository = &world.wf.repository;
    world.pull();
    assert_eq!(
        std::fs::read_to_string(repository.join("hello.txt")).unwrap(),
        "hi\n"
    );
    let subject = git_in(repository, &["log", "-1", "--format=%s", "main"]);
    assert!(subject.starts_with("Merge #"), "{subject}");
    assert_eq!(git_in(repository, &["status", "--porcelain"]), "");
    world.no_task_branches().await;
    assert_eq!(
        git_in(&world.bare(), &["worktree", "list"]).lines().count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn submitting_rebases_the_branch_onto_the_target_as_the_agent_commits() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
wf work submit
";
    let world = World::new(script).await;
    sign_commits(world.wf.root.path(), &world.bare());
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.push_file("other.txt", "other\n", "main moves on");
    let repository = &world.bare();
    let moved = git_in(repository, &["rev-parse", "main"]);
    std::fs::write(world.wf.data.join("go"), "").unwrap();

    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let commit = session["commit"].as_str().unwrap();
    assert_eq!(
        git_in(repository, &["rev-parse", &format!("{commit}^")]),
        moved,
        "the work is on top of main as it is now"
    );
    assert_eq!(
        git_in(repository, &["log", "-1", "--format=%s|%an|%cn", commit]),
        "add hello|@ada/coder|@ada/coder"
    );
    assert!(
        !git_in(repository, &["cat-file", "commit", commit]).contains("gpgsig"),
        "rebased like the agent's own commits: unsigned"
    );
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert!(git_in(repository, &["ls-tree", "main", "hello.txt"]).contains("hello.txt"));
    assert!(
        git_in(repository, &["cat-file", "commit", "main"]).contains("gpgsig"),
        "the merge commit is signed as git is configured"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_signed_by_the_device_verifies_against_the_workforce() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf work submit
";
    let world = World::new(script).await;
    world.machine_config("[commits]\nmerge_signing = \"device\"\n");
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "submitted");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let allowed = world.wf.root.path().join("allowed_signers");
    std::fs::write(&allowed, world.wf.run(&["device", "allowed-signers"])).unwrap();
    let verified = common::output(
        Command::new("git")
            .args([
                "-c",
                &format!("gpg.ssh.allowedSignersFile={}", allowed.display()),
            ])
            .args(["verify-commit", "main"])
            .current_dir(world.bare()),
    );
    let said = String::from_utf8_lossy(&verified.stderr);
    assert!(verified.status.success(), "{said}");
    assert!(said.contains("ada@"), "{said}");
}

/// Sets keys of `[merge]` in the policy, and `[commits] attribution`.
fn history_policy(world: &World, merge: &str, attribution: &str) {
    let policy = world.wf.run(&["policy", "show"]);
    let source = policy.replace("[merge]\n", &format!("[merge]\n{merge}"))
        + &format!("\n[commits]\nattribution = \"{attribution}\"\n");
    let path = world.wf.root.path().join("history-policy.toml");
    std::fs::write(&path, source).unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
}

#[test]
fn a_policy_without_agents_in_the_history_is_refused_where_merges_have_the_device_signature() {
    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let config = wf.root.path().join("config/workforce");
    std::fs::create_dir_all(&config).unwrap();
    let config = config.join("config.toml");
    std::fs::write(&config, "[commits]\nmerge_signing = \"device\"\n").unwrap();
    let before = wf.run(&["policy", "show"]);
    let policy = wf.root.path().join("policy.toml");
    let source = format!("{before}\n[commits]\nattribution = \"principal\"\n");
    std::fs::write(&policy, &source).unwrap();
    let apply = ["policy", "apply", policy.to_str().unwrap()];
    let refused = wf.fail(&apply);
    assert!(refused.contains("merge_signing"), "{refused}");
    assert_eq!(wf.run(&["policy", "show"]), before);

    std::fs::write(&config, "[commits]\nmerge_signing = \"unsigned\"\n").unwrap();
    wf.run(&apply);
    assert_eq!(wf.run(&["policy", "show"]), source);
}

/// The author, the committer and the message of each commit on the target after `base`, the
/// oldest first.
fn landed_since(world: &World, base: &str) -> Vec<String> {
    let range = format!("{base}..main");
    let format = "--format=%an|%cn|%B%x00";
    git_in(&world.bare(), &["log", "--reverse", format, &range])
        .split('\0')
        .map(|commit| commit.trim().to_string())
        .filter(|commit| !commit.is_empty())
        .collect()
}

fn main_of(world: &World) -> String {
    git_in(&world.bare(), &["rev-parse", "main"])
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_lands_as_its_commits_is_the_target_itself_and_is_still_known_as_the_tasks() {
    let script = "\
sh echo one > one.txt && git add one.txt && git commit -q -m \"add one\"
sh echo two > two.txt && git add two.txt && git commit -q -m \"add two\"
wf work submit
";
    let world = World::new(script).await;
    history_policy(&world, "landing = \"commits\"\n", "agent");
    let base = main_of(&world);
    let item = world.wf.add(&["--title", "Count to two"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(main_of(&world), session["commit"].as_str().unwrap());
    assert_eq!(
        landed_since(&world, &base),
        [
            "@ada/coder|@ada/coder|add one",
            "@ada/coder|@ada/coder|add two"
        ]
    );
    let diff = world.wf.run(&["task", "diff", short(&item)]);
    assert!(diff.contains("+one") && diff.contains("+two"), "{diff}");
    world.pull();
    for file in ["one.txt:1", "two.txt:1"] {
        let line = world.wf(&["blame", file]);
        assert_eq!(line["origin"]["kind"], "merged", "{line}");
        assert_eq!(line["task"]["title"], "Count to two", "{line}");
    }
    let before = world.wf(&["blame", ".workforce.toml:1"]);
    assert_eq!(before["origin"]["kind"], "outside_wf", "{before}");
}

#[tokio::test(flavor = "multi_thread")]
async fn squashed_work_has_the_message_the_agent_gives_when_it_submits() {
    let script = "\
sh echo one > one.txt && git add one.txt && git commit -q -m \"wip\"
sh echo two > two.txt && git add two.txt && git commit -q -m \"more wip\"
sh \"$WF_BIN\" work submit --note done > \"$XDG_DATA_HOME/refused\" 2>&1
sh \"$WF_BIN\" work submit --note done --message \"$(printf 'Count to two\\n\\nOne was not enough.')\"
";
    let world = World::new(script).await;
    history_policy(&world, "landing = \"squash\"\n", "agent");
    let base = main_of(&world);
    let item = world.wf.add(&["--title", "Counting"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "submitted");
    let refused = std::fs::read_to_string(world.wf.data.join("refused")).unwrap();
    assert!(refused.contains("--message"), "{refused}");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(
        landed_since(&world, &base),
        [format!(
            "@ada/coder|Test|Count to two\n\nOne was not enough.\n\nTask: #{}",
            short(&item)
        )]
    );
    let written: Vec<(String, String)> = comments(&world.item(&item))
        .as_array()
        .unwrap()
        .iter()
        .map(|comment| {
            let text = |key: &str| comment[key].as_str().unwrap().to_string();
            (text("kind"), text("text"))
        })
        .collect();
    let expected = [
        ("commit_message", "Count to two\n\nOne was not enough."),
        ("comment", "done"),
    ]
    .map(|(kind, text)| (kind.to_string(), text.to_string()));
    assert_eq!(written, expected);
    let diff = world.wf.run(&["task", "diff", short(&item)]);
    assert!(diff.contains("+one") && diff.contains("+two"), "{diff}");
}

/// Sets merge mode `origin` with keys of `[merge]`, and a bare copy of the repository as the origin.
fn origin_policy(world: &World, merge: &str) {
    let origin = world.wf.root.path().join("origin.git");
    git_in(
        world.wf.root.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            world.wf.repository.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    let source = world.wf.run(&["policy", "show"]).replace(
        "mode = \"local\"\n",
        &format!(
            "mode = \"origin\"\nrepository = \"{}\"\n{merge}",
            origin.display()
        ),
    );
    let policy = world.wf.root.path().join("origin-policy.toml");
    std::fs::write(&policy, source).unwrap();
    world.wf.run(&["policy", "apply", policy.to_str().unwrap()]);
}

/// Its work waits for its review, so nothing is opened at the origin.
#[tokio::test(flavor = "multi_thread")]
async fn work_for_a_pull_request_that_does_not_name_its_task_needs_what_it_says() {
    let script = "\
sh echo one > one.txt && git add one.txt && git commit -q -m \"count\"
sh \"$WF_BIN\" work submit --note done > \"$XDG_DATA_HOME/refused\" 2>&1
sh \"$WF_BIN\" work submit --note done --message \"Count to one\"
";
    let world = World::new(script).await;
    origin_policy(&world, "task_reference = \"omitted\"\n");
    let item = world.wf.add(&["--title", "Counting", "--review", "manual"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "submitted");
    let refused = std::fs::read_to_string(world.wf.data.join("refused")).unwrap();
    assert!(
        refused.contains("--message") && refused.contains("pull request"),
        "{refused}"
    );
    let item = world.item(&item);
    assert!(
        comments(&item).as_array().unwrap().iter().any(|comment| {
            comment["kind"] == "commit_message" && comment["text"] == "Count to one"
        }),
        "{item}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn commits_that_land_as_they_are_need_the_trailer_of_their_task() {
    commits_need_the_trailer(MergedBy::Daemon).await;
}

/// Its work waits for its review, so nothing is opened at the origin.
#[tokio::test(flavor = "multi_thread")]
async fn commits_for_a_pull_request_that_land_as_they_are_need_the_trailer_of_their_task() {
    commits_need_the_trailer(MergedBy::Origin).await;
}

/// The agent runs the command the refusal names, as it is written there, and submits again.
async fn commits_need_the_trailer(merged_by: MergedBy) {
    let script = "\
sh echo one > one.txt && git add one.txt && git commit -q -m \"add one\" -m \"Fixes: 12\"
sh echo two > two.txt && git add two.txt && git commit -q -m \"add two\" --trailer \"Task: #{item}\"
sh git commit -q --allow-empty -m \"say why\"
sh \"$WF_BIN\" work submit > \"$XDG_DATA_HOME/refused\" 2>&1
sh eval \"$(tr '`' '\\n' < \"$XDG_DATA_HOME/refused\" | grep '^git -c trailer')\" > \"$XDG_DATA_HOME/rebased\" 2>&1
wf work submit
";
    let world = World::new(script).await;
    let keys = "landing = \"commits\"\ntask_reference = \"trailer\"\n";
    let review = match merged_by {
        MergedBy::Daemon => {
            history_policy(&world, keys, "agent");
            "none"
        }
        MergedBy::Origin => {
            origin_policy(&world, keys);
            "manual"
        }
    };
    let base = main_of(&world);
    let item = world
        .wf
        .add(&["--title", "Count to two", "--review", review]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");

    let trailer = format!("Task: #{}", short(&item));
    let refused = std::fs::read_to_string(world.wf.data.join("refused")).unwrap();
    for told in ["add one: lacks", "say why: lacks", &trailer] {
        assert!(refused.contains(told), "{told}: {refused}");
    }
    assert!(!refused.contains("add two"), "it has it: {refused}");

    let submitted = session["commit"].as_str().unwrap();
    let range = format!("{base}..{submitted}");
    let format = "--format=%an|%B%x00";
    let written = git_in(&world.bare(), &["log", "--reverse", format, &range]);
    let written: Vec<&str> = written.split('\0').map(str::trim).collect();
    assert_eq!(
        written,
        [
            format!("@ada/coder|add one\n\nFixes: 12\n{trailer}"),
            format!("@ada/coder|add two\n\n{trailer}"),
            format!("@ada/coder|say why\n\n{trailer}"),
            String::new(),
        ]
    );
    match merged_by {
        MergedBy::Daemon => {
            world
                .wait("the merge", |world| world.item(&item)["state"] == "done")
                .await;
            assert_eq!(main_of(&world), submitted, "as they are");
        }
        MergedBy::Origin => assert_eq!(world.item(&item)["state"], "review"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_writes_the_trailer_into_a_merge_and_asks_nothing_of_the_agent() {
    let landed = landed_with_a_trailer("merge", "").await;
    assert_eq!(
        landed,
        [
            "@ada/coder|@ada/coder|wip",
            "Test|Test|Merge: Count to one\n\nTask: #ID"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_writes_the_trailer_into_a_squashed_commit_and_asks_nothing_of_the_agent() {
    let landed = landed_with_a_trailer("squash", " --message \"Count\"").await;
    assert_eq!(landed, ["@ada/coder|Test|Count\n\nTask: #ID"]);
}

/// What lands of one commit without a trailer, submitted with `message`, with `ID` for the task.
async fn landed_with_a_trailer(landing: &str, message: &str) -> Vec<String> {
    let script = format!(
        "\
sh echo one > one.txt && git add one.txt && git commit -q -m wip
sh \"$WF_BIN\" work submit --note done{message}
"
    );
    let world = World::new(&script).await;
    let keys = format!("landing = \"{landing}\"\ntask_reference = \"trailer\"\n");
    history_policy(&world, &keys, "agent");
    let base = main_of(&world);
    let item = world.wf.add(&["--title", "Count to one"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "submitted");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    landed_since(&world, &base)
        .into_iter()
        .map(|commit| commit.replace(short(&item), "ID"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_history_that_names_neither_wf_nor_its_tasks_refuses_commits_that_do() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello for #{item}\" -m \"Fixes #123\"
sh git commit -q --allow-empty -m \"by an agent\" --author \"@ada/coder <ada@example.com>\" -m \"Co-Authored-By: Claude <noreply@anthropic.com>\"
sh \"$WF_BIN\" work submit > \"$XDG_DATA_HOME/refused\" 2>&1
sh git reset -q --soft HEAD~2 && git commit -q -m \"add hello\" -m \"Fixes #123\"
wf work submit
";
    let world = World::new(script).await;
    history_policy(&world, "task_reference = \"omitted\"\n", "principal");
    let base = main_of(&world);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let refused = std::fs::read_to_string(world.wf.data.join("refused")).unwrap();
    for told in [
        format!("#{}", short(&item)).as_str(),
        "add hello for",
        "by an agent",
        "Co-Authored-By",
        "git reset",
        "--reset-author",
    ] {
        assert!(refused.contains(told), "{told}: {refused}");
    }
    assert!(!refused.contains("`#123`"), "{refused}");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(
        landed_since(&world, &base),
        [
            "Test|Test|add hello\n\nFixes #123",
            "Test|Test|Merge: Add hello"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn commits_merged_here_leave_no_trace_of_wf_at_the_origin() {
    merged_here_without_a_trace("commits").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn squashed_work_merged_here_leaves_no_trace_of_wf_at_the_origin() {
    merged_here_without_a_trace("squash").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commits_merged_by_pull_request_leave_no_trace_of_wf_at_the_origin() {
    merged_by_pull_request_without_a_trace("commits").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn squashed_work_merged_by_pull_request_leaves_no_trace_of_wf_at_the_origin() {
    merged_by_pull_request_without_a_trace("squash").await;
}

/// As on a machine whose git config names nobody.
#[tokio::test(flavor = "multi_thread")]
async fn work_waits_until_git_has_an_address_and_the_inbox_says_how_to_set_it() {
    const SET_IT: &str = "git config --global user.email '<value>'";
    let setup = World::without_daemon(&[(
        "coder",
        "sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"\n\
         wf work submit --note \"done\"\n",
    )]);
    let (_, workforce) = wf_cli::workspace::require_workforce(&setup.wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(setup.wf.data.join("workforce")).workforce(&workforce),
    );
    git_in(&bare, &["config", "--unset", "user.email"]);
    let world = setup.start_daemon().await;
    let item = world.wf.add(&["--title", "Add hello"]);
    world.automate("coder", "work");
    let faults = |world: &World| -> Vec<Value> {
        let inbox = world.wf(&["inbox"]);
        let entries = inbox.as_array().unwrap().iter();
        entries
            .filter(|entry| entry["kind"] == "machine_fault")
            .cloned()
            .collect()
    };
    world
        .wait("the inbox to name the address", |world| {
            !faults(world).is_empty()
        })
        .await;
    let found = faults(&world);
    assert_eq!(found.len(), 1, "{found:?}");
    let what = found[0]["what"].as_str().unwrap();
    assert!(what.contains(SET_IT), "{what}");

    let refused = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "coder"]);
    assert!(refused.contains("user.email"), "{refused}");
    assert!(refused.contains(SET_IT), "{refused}");
    assert!(world.sessions().is_empty());

    git_in(&bare, &["config", "user.email", "ada@example.com"]);
    world
        .dispatched(|world| {
            world.wf.add(&["--title", "Later", "--draft"]);
        })
        .await;
    assert_eq!(world.ended_session().await["status"], "submitted");
    assert!(faults(&world).is_empty());
}

/// The origin cannot be reached when the task is written, so its target is fetched only later.
#[tokio::test(flavor = "multi_thread")]
async fn an_auto_agent_starts_once_the_target_of_its_task_came_from_the_origin() {
    let (mut setup, origin) = without_trace("commits", MergedBy::Origin);
    setup.intervals.ask_origin = Duration::from_millis(200);
    let away = origin.with_extension("away");
    std::fs::rename(&origin, &away).unwrap();
    let world = setup.start_daemon().await;
    world.daemon().use_forge(Arc::new(FakeForge::default()));
    world.automate("coder", "work");
    add_to_own_branch(&world);
    world
        .wait("the dispatcher to leave the task", |world| {
            let waits = format!("waits for its target {OWN_BRANCH} to arrive");
            world.log.after(0).contains(&waits)
        })
        .await;
    assert!(world.sessions().is_empty());

    std::fs::rename(&away, &origin).unwrap();
    assert_eq!(world.ended_session().await["status"], "submitted");
    assert_eq!(world.sessions().len(), 1);
}

/// The branch the work without a trace goes into.
const OWN_BRANCH: &str = "durations";

/// Merge mode `local`: the daemon merges, and the principal pushes all their branches and tags to
/// the origin.
async fn merged_here_without_a_trace(landing: &str) {
    let (setup, origin) = without_trace(landing, MergedBy::Daemon);
    let world = setup.start_daemon().await;
    let item = add_to_own_branch(&world);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let repository = &world.wf.repository;
    git_in(repository, &["switch", "--quiet", OWN_BRANCH]);
    git_in(repository, &["push", "--quiet", "--all", "origin"]);
    git_in(repository, &["push", "--quiet", "--tags", "origin"]);
    assert_eq!(
        refs_of(&origin),
        ["refs/heads/durations", "refs/heads/main"]
    );
    assert_landed_without_a_trace(&world, &origin, &item, landing);
}

/// Merge mode `origin`: others see the pull request and its branch before the origin merges it.
async fn merged_by_pull_request_without_a_trace(landing: &str) {
    let (mut setup, origin) = without_trace(landing, MergedBy::Origin);
    setup.intervals.ask_origin = Duration::from_millis(200);
    let world = setup.start_daemon().await;
    let forge = Arc::new(FakeForge::default());
    world.daemon().use_forge(forge.clone());
    let item = add_to_own_branch(&world);
    let own_branch = format!("refs/heads/{OWN_BRANCH}");
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the pull request", |_| !forge.pull_requests().is_empty())
        .await;
    let opened = forge.pull_requests().remove(0);
    assert_eq!(
        (opened.title.as_str(), opened.body.as_str()),
        ("Parse durations", "Hours and minutes.")
    );
    let mut expected = [
        format!("refs/heads/{}", opened.branch),
        own_branch.clone(),
        "refs/heads/main".to_string(),
    ];
    expected.sort();
    assert_eq!(refs_of(&origin), expected);
    assert_names_nothing_of_wf(&world, &item, "the branch", &opened.branch);
    assert_no_trace_in_objects(&world, &origin, &item);

    // The origin merges with a fast-forward, which keeps the commits as they were pushed.
    git_in(&origin, &["update-ref", &own_branch, &opened.branch]);
    let merged = git_in(&origin, &["rev-parse", OWN_BRANCH]);
    forge.set_state(
        &opened.pull_request,
        PullRequestState::Merged {
            commit: CommitId::Git(merged.parse().unwrap()),
        },
    );
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    world
        .wait("the branch to go at the origin", |_| {
            refs_of(&origin) == ["refs/heads/durations", "refs/heads/main"]
        })
        .await;
    assert_landed_without_a_trace(&world, &origin, &item, landing);
}

#[derive(Clone, Copy)]
enum MergedBy {
    Daemon,
    Origin,
}

/// A workforce founded with `wf init --without-trace` on a checkout whose commits are signed and
/// which has an origin, with an agent that commits all it finds in its repository; and the origin.
fn without_trace(landing: &str, merged_by: MergedBy) -> (WorldSetup, PathBuf) {
    let wf = Sandbox::new();
    init_repository(&wf.repository);
    sign_commits(wf.root.path(), &wf.repository);
    let origin = wf.root.path().join("origin.git");
    let (checkout, at_origin) = (wf.repository.to_str().unwrap(), origin.to_str().unwrap());
    git_in(
        wf.root.path(),
        &["clone", "--quiet", "--bare", checkout, at_origin],
    );
    git_in(&wf.repository, &["remote", "add", "origin", at_origin]);
    git_in(&wf.repository, &["branch", OWN_BRANCH]);
    git_in(&wf.repository, &["push", "--quiet", "origin", OWN_BRANCH]);
    std::fs::write(wf.repository.join(".git/info/exclude"), ".workforce.toml\n").unwrap();

    wf.run(&["init", "--name", "quarry", "--without-trace"]);
    let mode = match merged_by {
        MergedBy::Daemon => "mode = \"local\"\n".to_string(),
        MergedBy::Origin => format!("mode = \"origin\"\nrepository = \"{at_origin}\"\n"),
    };
    let policy = wf
        .run(&["policy", "show"])
        .replace("review = \"manual\"\n", "review = \"none\"\n")
        .replace(
            "landing = \"commits\"\n",
            &format!("landing = \"{landing}\"\n"),
        )
        .replace("mode = \"local\"\n", &mode);
    let path = wf.root.path().join("policy.toml");
    std::fs::write(&path, policy).unwrap();
    wf.run(&["policy", "apply", path.to_str().unwrap()]);

    let message = match (landing, merged_by) {
        ("commits", MergedBy::Daemon) => "",
        _ => " --message \"$(printf 'Parse durations\\n\\nHours and minutes.')\"",
    };
    let script = format!(
        "\
sh echo 1h > hours.txt && git add --all && git commit -q -m \"parse hours\"
sh echo 1m > minutes.txt && git add --all && git commit -q -m \"parse minutes\"
sh \"$WF_BIN\" work submit --note done{message}
"
    );
    (World::with_agents(wf, &[("coder", &script)]), origin)
}

fn add_to_own_branch(world: &World) -> String {
    world
        .wf
        .add(&["--title", "Durations", "--target", OWN_BRANCH])
}

/// Every ref of `repository`, sorted.
fn refs_of(repository: &Path) -> Vec<String> {
    git_in(repository, &["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_string)
        .collect()
}

/// Asserts that the work is at the origin on its branch, with the author, committer, message and
/// signature it would have from the principal, and that nothing else is.
fn assert_landed_without_a_trace(world: &World, origin: &Path, item: &str, landing: &str) {
    let (messages, signature): (&[&str], _) = match landing {
        // Agents do not sign, so their commits land unsigned.
        "commits" => (&["parse hours", "parse minutes"], None),
        "squash" => (
            &["Parse durations\n\nHours and minutes."],
            Some("gpgsig fake signature"),
        ),
        other => panic!("no expectation for landing {other}"),
    };
    let range = format!("main..{OWN_BRANCH}");
    let landed = git_in(origin, &["rev-list", "--reverse", &range]);
    let landed: Vec<&str> = landed.lines().collect();
    assert_eq!(landed.len(), messages.len(), "{landed:?}");
    for (commit, message) in landed.into_iter().zip(messages) {
        let raw = git_in(origin, &["cat-file", "commit", commit]);
        let (headers, said) = raw.split_once("\n\n").unwrap();
        assert_eq!(said, *message);
        for role in ["author", "committer"] {
            let by = format!("{role} Test <test@example.com> ");
            assert!(headers.lines().any(|line| line.starts_with(&by)), "{raw}");
        }
        let signed = headers.lines().find(|line| line.starts_with("gpgsig"));
        assert_eq!(signed, signature, "{raw}");
    }
    let files = git_in(origin, &["ls-tree", "-r", "--name-only", OWN_BRANCH]);
    assert_eq!(files, "file.txt\nhours.txt\nminutes.txt");
    assert_no_trace_in_objects(world, origin, item);

    let checkout = &world.wf.repository;
    assert!(checkout.join(".workforce.toml").is_file());
    let status = git_in(
        checkout,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    assert_eq!(status, "");
}

/// Asserts that no commit, tree, file or tag in the repository `origin`, whether or not a ref
/// still reaches it, names anything of wf.
fn assert_no_trace_in_objects(world: &World, origin: &Path, item: &str) {
    let objects = git_in(
        origin,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname)",
        ],
    );
    assert!(!objects.is_empty());
    for object in objects.lines() {
        let text = git_in(origin, &["cat-file", "-p", object]);
        assert_names_nothing_of_wf(world, item, object, &text);
    }
}

fn assert_names_nothing_of_wf(world: &World, item: &str, what: &str, text: &str) {
    let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
    let text = text.to_lowercase();
    for name in [
        "wf",
        "workforce",
        "quarry",
        &workforce.to_string(),
        short(item),
        "coder",
        "@ada",
    ] {
        assert!(!text.contains(name), "{what} names `{name}`: {text}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_signs_merges_with_its_device_key_cannot_leave_wf_out_of_the_history() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf work submit
";
    let world = World::new(script).await;
    history_policy(&world, "", "principal");
    // Set after the policy, as on another machine than the one that set the policy.
    world.machine_config("[commits]\nmerge_signing = \"device\"\n");
    let base = main_of(&world);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "submitted");
    world
        .wait("the conflict in the inbox", |world| {
            inbox(world).iter().any(|entry| {
                entry["kind"] == "cannot_merge"
                    && entry["what"]
                        .as_str()
                        .is_some_and(|what| what.contains("merge_signing"))
            })
        })
        .await;
    assert_eq!(main_of(&world), base, "nothing is merged");

    world.machine_config("[commits]\nmerge_signing = \"unsigned\"\n");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(
        landed_since(&world, &base),
        [
            "Test|Test|add hello".to_string(),
            format!("Test|Test|Merge #{}: Add hello", short(&item))
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn packing_and_collecting_garbage_in_either_repository_changes_nothing() {
    let script = "\
sh echo a > a.txt && git add a.txt && git commit -q -m a && touch \"$XDG_DATA_HOME/committed\"
sh while [ ! -f \"$XDG_DATA_HOME/packed\" ]; do sleep 0.1; done
turn
sh git pack-refs --all && git gc -q
sh echo b > b.txt && git add b.txt && git commit -q -m b
wf work submit
";
    let world = World::importing_often(script).await;
    let item = world.wf.add(&["--title", "Two turns"]);
    start_session(&world, &item);
    world
        .wait("the first commit", |world| {
            world.wf.data.join("committed").exists()
        })
        .await;
    // The first commit is copied into wf's repository, which packs and collects.
    world
        .wait("the first commit to be copied", |world| {
            git_in(
                &world.bare(),
                &["log", "--oneline", "--branches=wf/*", "--not", "main"],
            )
            .contains(" a")
        })
        .await;
    git_in(&world.bare(), &["pack-refs", "--all"]);
    git_in(&world.bare(), &["gc", "-q"]);
    std::fs::write(world.wf.data.join("packed"), "").unwrap();

    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    world.pull();
    assert!(world.wf.repository.join("a.txt").is_file());
    assert!(world.wf.repository.join("b.txt").is_file());
    git_in(&world.bare(), &["fsck", "--strict"]);
    git_in(&world.wf.repository, &["fsck", "--strict"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn releasing_reopens_the_item_and_keeps_the_branch() {
    let script = "\
sh echo wip > wip.txt && git add wip.txt && git commit -q -m wip
wf work release --note \"I cannot do this\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Hard one"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "released");

    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert!(
        comments(&shown)
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["kind"] == "comment" && note["text"] == "I cannot do this")
    );
    assert!(!git_in(&world.bare(), &["branch", "--list", "wf/*"]).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn wf_in_a_session_reaches_its_daemon_wherever_the_socket_and_data_directory_are() {
    // The daemon's socket is in a runtime directory of its own, outside the data directory, as
    // with `XDG_RUNTIME_DIR` on Linux, and the session has no `XDG_RUNTIME_DIR`. The harness is
    // given an `XDG_DATA_HOME` of its own, as OpenCode is in a sandbox.
    let script = "\
sh env XDG_DATA_HOME=\"$PWD/elsewhere\" \"$WF_BIN\" work release --note moved
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Moved"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "released");
    let shown = world.item(&item);
    assert!(
        comments(&shown)
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["text"] == "moved"),
        "{shown}"
    );
}

#[test]
fn wf_in_a_session_says_at_once_that_its_daemon_does_not_answer() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let item = wf.add(&["--title", "Some work"]);
    let socket = wf.root.path().join("run/workforce/daemon.sock");

    let ran = output(
        wf.command(&["comment", &item, "done"])
            .env("WF_SESSION_TOKEN", "00".repeat(32))
            .env("WF_DAEMON_SOCKET", &socket),
    );

    assert!(!ran.status.success());
    let error = String::from_utf8_lossy(&ran.stderr);
    assert!(
        error.contains(&format!(
            "this session's daemon does not answer on {}",
            socket.display()
        )),
        "{error}"
    );
}

/// The events of the log, read from the daemon of the world.
fn logged_events(world: &World) -> Vec<wf_core::event::Event> {
    let (mut client, workforce) = world.principal_client();
    client.events(workforce).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_counts_what_an_ended_session_used_into_the_log() {
    // The session ends during its second turn, which the harness still finishes: the count waits
    // for it.
    let script = "\
usage 100 20 0.25
tool Read file
turn
usage 50 10 0.40
wf work release --note \"done\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Count me"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    let counted = |world: &World| {
        logged_events(world).into_iter().find_map(|event| {
            let EventBody::SessionUsage(counted) = event.content.body else {
                return None;
            };
            Some(counted)
        })
    };
    world
        .wait("the count of the session", |world| counted(world).is_some())
        .await;
    let counted = counted(&world).unwrap();
    assert_eq!(counted.session.to_string(), session["id"].as_str().unwrap());
    let counted_session = counted.session;
    let usage = counted.usage;
    assert_eq!(usage.counting, wf_harness::usage::COUNTING);
    assert_eq!(
        (
            usage.turns,
            usage.turns_without_tokens,
            usage.turns_without_cost
        ),
        (2, 0, 0)
    );
    let tokens = usage.total_tokens();
    assert_eq!((tokens.input, tokens.output), (150, 30));
    // The cost of one connection is its last.
    assert_eq!(usage.cost.get("USD"), Some(&400_000));
    assert_eq!(usage.tool_calls, 1);
    assert!(usage.turn_time_ms > 0);
    // Where the time went, from the same count.
    let tool_time = logged_events(&world)
        .into_iter()
        .find_map(|event| {
            let EventBody::SessionTime(counted) = event.content.body else {
                return None;
            };
            (counted.session == counted_session).then_some(counted.tool_time)
        })
        .expect("the time of the session");
    assert_eq!(tool_time.counting, wf_harness::usage::COUNTING);
    assert!(tool_time.total_ms <= usage.turn_time_ms);

    let log = world.wf.run(&["log"]);
    assert!(log.contains("SessionUsage"), "{log}");
    assert!(log.contains("SessionTime"), "{log}");
    assert!(log.contains("used 2 turns in"), "{log}");
    let export = world.wf.run(&["export"]);
    let exported: Value = export
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|line| line["kind"] == "SessionUsage")
        .expect("the count in the export");
    let body = &exported["content"]["body"];
    assert_eq!(body["usage"]["turns"], 2, "{body}");
    assert_eq!(body["usage"]["cost"]["USD"], 400_000, "{body}");
    assert_eq!(body["usage"]["tokens"][0]["tokens"]["input"], 150, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_an_older_wf_counted_gets_the_names_of_its_commands_from_the_next_daemon() {
    let setup = World::without_daemon(&[("coder", "")]);
    let item = setup.wf.add(&["--title", "Count me again"]);
    let session = setup
        .wf
        .author(session_started("coder", item.parse().unwrap()))
        .id()
        .into();
    setup.wf.author(end_session(session, EndReason::Released));
    let older = wf_harness::usage::COUNTING - 1;
    setup.wf.author(count_usage(
        session,
        Usage {
            counting: older,
            turns: 1,
            turn_time_ms: 60_000,
            tool_calls: 1,
            ..Usage::default()
        },
    ));
    setup.wf.author(count_time(
        session,
        ToolTime {
            counting: older,
            total_ms: 50_000,
            by_command: [("for; do; done".to_owned(), 50_000)].into(),
            ..ToolTime::default()
        },
    ));
    let (_, workforce) = wf_cli::workspace::require_workforce(&setup.wf.repository).unwrap();
    let transcript =
        wf_daemon::DataDir::new(setup.wf.data.join("workforce")).transcript(&workforce, session);
    std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    let lines = [
        r#"{"at":"2026-11-18T12:00:00Z","direction":"to_agent","message":{"id":"1","method":"session/prompt","params":{"prompt":[]}}}"#,
        r#"{"at":"2026-11-18T12:00:05Z","direction":"from_agent","message":{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"a","kind":"execute","rawInput":{"command":"for c in a b; do cargo test -p $c; done"}}}}}"#,
        r#"{"at":"2026-11-18T12:00:55Z","direction":"from_agent","message":{"method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed"}}}}"#,
        r#"{"at":"2026-11-18T12:01:00Z","direction":"from_agent","message":{"id":"1","result":{}}}"#,
    ];
    std::fs::write(&transcript, lines.join("\n")).unwrap();
    let shown = |wf: &Sandbox| wf.run(&["task", "show", short(&item)]);
    let before = shown(&setup.wf);
    assert!(before.contains("(for; do; done 50.0s)"), "{before}");

    let world = setup.start_daemon().await;
    world
        .wait("the new names of the commands", |world| {
            shown(&world.wf).contains("(cargo test 50.0s)")
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_left_without_a_count_is_counted_when_the_daemon_starts() {
    let mut world = World::new("usage 100 20 0.25\nwf work release --note \"done\"\n").await;
    let item = world.wf.add(&["--title", "Count me later"]);
    world
        .daemon()
        .fail_next_write(|body| matches!(body, EventBody::SessionUsage(_)));
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the count to fail", |world| {
            world.log.contains("could not count what session")
        })
        .await;
    let counts = |world: &World| {
        logged_events(world)
            .iter()
            .filter(|event| matches!(event.content.body, EventBody::SessionUsage(_)))
            .count()
    };
    assert_eq!(counts(&world), 0);

    world.restart().await;
    world
        .wait("the count at the start", |world| counts(world) == 1)
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_counted_without_its_time_gets_it_when_the_daemon_starts() {
    // As a session counted before tool time was: what it used is in the log, its time is not.
    let mut world = World::new("usage 100 20 0.25\nwf work release --note \"done\"\n").await;
    let item = world.wf.add(&["--title", "Time me later"]);
    world
        .daemon()
        .fail_next_write(|body| matches!(body, EventBody::SessionTime(_)));
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the count to fail", |world| {
            world.log.contains("could not count what session")
        })
        .await;
    let counts = |world: &World| {
        let events = logged_events(world);
        let count = |of: fn(&EventBody) -> bool| {
            events
                .iter()
                .filter(|event| of(&event.content.body))
                .count()
        };
        (
            count(|body| matches!(body, EventBody::SessionUsage(_))),
            count(|body| matches!(body, EventBody::SessionTime(_))),
        )
    };
    assert_eq!(counts(&world), (1, 0));
    let shown = world.wf.run(&["task", "show", &item]);
    assert!(
        shown.contains("time not counted yet for 1 session"),
        "{shown}"
    );

    world.restart().await;
    world
        .wait("the time at the start", |world| counts(world).1 == 1)
        .await;
    // What it used was counted the same again, so it is not written twice.
    assert_eq!(counts(&world), (1, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_names_its_head_on_a_comment_when_it_moved_and_on_its_end() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello && \"$WF_BIN\" comment {item} \"first\" && \"$WF_BIN\" comment {item} \"second\" && echo more > more.txt && git add more.txt && git commit -q -m more && \"$WF_BIN\" comment {item} \"third\"
sh echo again > more.txt && git commit -q -am again
wf work release --note \"stopping\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Name the head"]);
    start_session(&world, &item);
    world.ended_session().await;

    let events = logged_events(&world);
    let comment_head = |text: &str| {
        events.iter().find_map(|event| {
            let EventBody::Commented(comment) = &event.content.body else {
                return None;
            };
            (comment.text == text).then_some(comment.head)
        })
    };
    let first = comment_head("first")
        .expect("the first comment")
        .expect("a head");
    assert_eq!(
        comment_head("second"),
        Some(None),
        "the branch did not move since the first comment named it"
    );
    let third = comment_head("third")
        .expect("the third comment")
        .expect("a head");
    assert_ne!(first, third);
    assert_eq!(
        comment_head("stopping"),
        Some(None),
        "the note of an end is not a step report; the end names the head"
    );
    let ended = events
        .iter()
        .find_map(|event| {
            let EventBody::SessionEnded(ended) = &event.content.body else {
                return None;
            };
            Some(ended)
        })
        .expect("the end");
    let last = ended
        .head
        .expect("a work session names its head when it ends");
    assert_ne!(last, third, "the commit after the last comment");
    assert_eq!(
        git_in(
            &world.bare(),
            &["rev-parse", &format!("wf/{}", &item[..12])]
        ),
        last.to_string()
    );
    for named in [first, third, last] {
        git_in(
            &world.bare(),
            &["cat-file", "-e", &format!("{named}^{{commit}}")],
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_transcript_records_a_snapshot_of_uncommitted_work_at_comments_and_turn_ends_that_changed_it()
 {
    let script = "\
sh echo one > edit.txt && \"$WF_BIN\" comment {item} \"editing\"
turn
sh echo two > edit.txt
turn
say nothing changed
turn
wf comment {item} \"still two\"
wf work release --note \"stopping\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Edit without committing"]);
    start_session(&world, &item);
    world.ended_session().await;

    let workforce_directory = world.bare().parent().unwrap().to_path_buf();
    let transcripts: Vec<PathBuf> = std::fs::read_dir(workforce_directory.join("transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    let [transcript] = transcripts.as_slice() else {
        panic!("one transcript: {transcripts:?}");
    };
    let snapshots: Vec<Value> = std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["direction"] == "wf" && entry["message"]["snapshot"].is_string())
        .map(|entry| entry["message"].clone())
        .collect();
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot["at"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["comment", "turn_end", "comment", "comment"],
        "the turn end after the comment and the one that changed nothing record none, a comment \
         always does, as does the note of the release: {snapshots:?}"
    );
    let comment = logged_events(&world)
        .iter()
        .find_map(|event| {
            let EventBody::Commented(comment) = &event.content.body else {
                return None;
            };
            (comment.text == "editing").then(|| wf_core::id::CommentId::from(event.id()))
        })
        .expect("the comment");
    assert_eq!(
        snapshots[0]["comment"],
        wf_core::id::HashId::to_base32(&comment)
    );
    let snapshot_repository = workforce_directory.join("snapshots").join(&item[..12]);
    let edited = |snapshot: &Value| {
        let tree = snapshot["snapshot"].as_str().unwrap();
        git_in(
            &snapshot_repository,
            &["cat-file", "blob", &format!("{tree}:edit.txt")],
        )
    };
    assert_eq!(edited(&snapshots[0]), "one");
    assert_eq!(edited(&snapshots[1]), "two");
    assert_eq!(snapshots[1]["left_out"], serde_json::json!([]));
    assert_eq!(snapshots[2]["snapshot"], snapshots[1]["snapshot"]);
    // Nothing was committed: the uncommitted part is against where the branch started.
    let branch = git_in(
        &world.bare(),
        &["rev-parse", &format!("wf/{}", &item[..12])],
    );
    for snapshot in &snapshots {
        assert_eq!(snapshot["head"], branch.as_str());
    }
}

/// The snapshot entries in the one transcript of `world`.
fn recorded_snapshots(world: &World) -> Vec<Value> {
    let workforce_directory = world.bare().parent().unwrap().to_path_buf();
    let transcripts: Vec<PathBuf> = std::fs::read_dir(workforce_directory.join("transcripts"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "jsonl")
        })
        .collect();
    let [transcript] = transcripts.as_slice() else {
        panic!("one transcript: {transcripts:?}");
    };
    std::fs::read_to_string(transcript)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|entry| entry["direction"] == "wf" && entry["message"]["snapshot"].is_string())
        .map(|entry| entry["message"].clone())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_transcript_records_a_snapshot_at_the_end_of_each_block_of_tool_calls_that_changed_the_files()
 {
    // The agent goes on once the snapshot of a block is recorded, as an agent that writes on for a
    // while after its calls.
    let blocks = |count: usize| {
        format!(
            "sh until [ $(cat \"$WF_DATA_DIR\"/*/transcripts/*.jsonl | grep -c '\"at\":\"block\"') -ge {count} ]; do sleep 0.05; done"
        )
    };
    let script = format!(
        "\
sh echo one > notes.txt && echo kept > kept.txt && git add . && git commit -q -m notes
tool Run sed
sh sed -i.bak s/one/two/ notes.txt && rm notes.txt.bak
say Changed it.
{}
say Still the same message.
tool Read notes.txt
say Read it.
tool Run rm
sh rm notes.txt
say Removed it.
{}
say That is all.
turn
wf work release --note \"stopping\"
",
        blocks(1),
        blocks(2)
    );
    let world = World::new(&script).await;
    let item = world.wf.add(&["--title", "Edit through the shell"]);
    start_session(&world, &item);
    world.ended_session().await;

    let snapshots = recorded_snapshots(&world);
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot["at"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["block", "block", "comment"],
        "the block that only read and the turn end after the last block record none, the note of \
         the release does: \
         {snapshots:?}"
    );
    let workforce_directory = world.bare().parent().unwrap().to_path_buf();
    let snapshot_repository = workforce_directory.join("snapshots").join(&item[..12]);
    let files = |snapshot: &Value| {
        let tree = snapshot["snapshot"].as_str().unwrap();
        git_in(&snapshot_repository, &["ls-tree", "--name-only", tree])
    };
    let notes = |snapshot: &Value| {
        let tree = snapshot["snapshot"].as_str().unwrap();
        git_in(
            &snapshot_repository,
            &["cat-file", "blob", &format!("{tree}:notes.txt")],
        )
    };
    assert_eq!(notes(&snapshots[0]), "two", "what sed changed");
    assert!(files(&snapshots[0]).lines().any(|file| file == "notes.txt"));
    assert!(
        !files(&snapshots[1]).lines().any(|file| file == "notes.txt"),
        "what rm deleted"
    );
    // The first block changed the files against where the branch started, before the commit
    // made in it; the second against the first.
    assert_eq!(
        snapshots[0]["changes"]["files"],
        serde_json::json!([
            {"path": "kept.txt", "change": "added", "added": 1, "removed": 0},
            {"path": "notes.txt", "change": "added", "added": 1, "removed": 0},
        ])
    );
    assert_eq!(
        snapshots[1]["changes"],
        serde_json::json!({
            "against": snapshots[0]["snapshot"],
            "files": [{"path": "notes.txt", "change": "deleted", "added": 0, "removed": 1}],
        })
    );
    let watched = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    let changed = |files: &str| {
        watched
            .find(files)
            .unwrap_or_else(|| panic!("{files} in {watched}"))
    };
    assert!(
        changed("2 files changed") < changed("Changed it.")
            && changed("Changed it.") < changed("1 file changed")
            && changed("1 file changed") < changed("Removed it."),
        "each block's files before the text after it: {watched}"
    );
    assert!(watched.contains("notes.txt (deleted)"), "{watched}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fifty_tool_calls_without_text_end_a_block() {
    let calls = "tool Run\n".repeat(49);
    let script = format!(
        "sh echo one > notes.txt\n{calls}sh echo two > notes.txt\ntool Run\nturn\nwf work release --note \"stopping\"\n"
    );
    let world = World::new(&script).await;
    let item = world.wf.add(&["--title", "Call tools without a word"]);
    start_session(&world, &item);
    world.ended_session().await;

    let snapshots = recorded_snapshots(&world);
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot["at"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["block", "comment"],
        "the fiftieth call ends the block, the turn end after it changed nothing, and the note of \
         the release records one: \
         {snapshots:?}"
    );
}

/// Runs a session that edits, commits and ends itself with `end` in one run of calls, and returns
/// its only snapshot, which has the edit.
async fn snapshot_of_work_ended_with(end: &str) -> (World, String, Value) {
    let script =
        format!("sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello\n{end}\n");
    let world = World::new(&script).await;
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;

    let snapshots = recorded_snapshots(&world);
    let [snapshot] = snapshots.as_slice() else {
        panic!("one snapshot, at the end: {snapshots:?}");
    };
    assert_eq!(
        snapshot["changes"]["files"],
        serde_json::json!([{"path": "hello.txt", "change": "added", "added": 1, "removed": 0}])
    );
    (world, item, snapshot.clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn work_since_the_last_snapshot_is_in_one_when_a_submission_ends_the_session() {
    let (_world, _item, snapshot) = snapshot_of_work_ended_with("wf work submit").await;
    assert_eq!(snapshot["at"], "turn_end");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_note_of_a_submission_or_release_shows_the_work_the_session_ended_with() {
    for end in ["submit", "release"] {
        let (world, item, snapshot) =
            snapshot_of_work_ended_with(&format!("wf work {end} --note \"that is all\"")).await;
        assert_eq!(snapshot["at"], "comment");
        let note = snapshot["comment"].as_str().unwrap();
        let shown = world.wf.run(&["task", "diff", short(&item), "--at", note]);
        assert!(shown.contains("hello.txt"), "{end}: {shown}");
    }
}

/// Edits without committing.
const EDITS: &str = "sh echo hi > hello.txt\n";

/// Starts a session whose script begins with [`EDITS`] and waits until its edit is made.
async fn start_editing(world: &World) -> String {
    let item = world.wf.add(&["--title", "Interrupted"]);
    let session = start_session(world, &item);
    world
        .wait("the edit", |world| {
            let path = output(&mut world.wf.command(&["task", "path", short(&item)]));
            let repository = PathBuf::from(String::from_utf8(path.stdout).unwrap().trim());
            std::fs::read_to_string(repository.join("hello.txt")).is_ok_and(|text| text == "hi\n")
        })
        .await;
    session
}

/// Asserts that the only snapshot of `world` is one at the end of a turn that has the edit.
fn assert_the_edit_is_in_a_snapshot(world: &World) {
    let snapshots = recorded_snapshots(world);
    let [snapshot] = snapshots.as_slice() else {
        panic!("one snapshot, at the end: {snapshots:?}");
    };
    assert_eq!(snapshot["at"], "turn_end");
    assert_eq!(
        snapshot["changes"]["files"],
        serde_json::json!([{"path": "hello.txt", "change": "added", "added": 1, "removed": 0}])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn work_since_the_last_snapshot_is_in_one_when_the_principal_stops_the_session() {
    let world = World::new(&format!("{EDITS}hang\n")).await;
    let session = start_editing(&world).await;
    world.wf.run(&["session", "stop", short(&session)]);
    assert_eq!(world.ended_session().await["status"], "cancelled");
    assert_the_edit_is_in_a_snapshot(&world);
}

#[tokio::test(flavor = "multi_thread")]
async fn work_since_the_last_snapshot_is_in_one_when_the_harness_fails() {
    let world = World::new(&format!("{EDITS}crash\n")).await;
    let item = world.wf.add(&["--title", "Interrupted"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "failed");
    assert_the_edit_is_in_a_snapshot(&world);
}

#[tokio::test(flavor = "multi_thread")]
async fn work_a_stopped_daemon_left_is_in_a_snapshot_when_the_next_one_cannot_resume_its_session() {
    let script = format!("{EDITS}hang\n");
    let mut setup = World::without_daemon(&[("coder", script.as_str())]);
    setup.reopens = "";
    let mut world = setup.start_daemon().await;
    // In v2 the fake agent always offers to resume.
    world.machine_config("[acp]\nprotocol = \"v1\"\n");
    start_editing(&world).await;
    world.halt().await;
    assert_eq!(recorded_snapshots(&world), Vec::<Value>::new());
    world.start_again().await;
    assert_eq!(world.ended_session().await["status"], "interrupted");
    assert_the_edit_is_in_a_snapshot(&world);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_agent_was_never_prompted_has_no_snapshot() {
    let world = World::new("unstartable\n").await;
    let item = world
        .wf
        .add(&["--title", "Unreachable", "--recovery", "none"]);
    start_session(&world, &item);
    assert_eq!(world.ended_session().await["status"], "harness_unreachable");
    assert_eq!(recorded_snapshots(&world), Vec::<Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_snapshots_of_an_item_stay_after_its_agent_repository_is_removed_on_the_merge() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf comment {item} \"wrote it\"
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    let workforce_directory = world.bare().parent().unwrap().to_path_buf();
    let agent_repository = workforce_directory.join("repos").join(&item[..12]);
    world
        .wait(
            "the merge and the removal of the agent repository",
            |world| world.item(&item)["state"] == "done" && !agent_repository.exists(),
        )
        .await;

    let snapshot_repository = workforce_directory.join("snapshots").join(&item[..12]);
    let trees = git_in(
        &snapshot_repository,
        &["for-each-ref", "--format=%(objectname)", "refs/snapshots"],
    );
    let tree = trees.lines().next().expect("the session's latest snapshot");
    assert_eq!(
        git_in(
            &snapshot_repository,
            &["cat-file", "blob", &format!("{tree}:hello.txt")]
        ),
        "hi"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_work_session_without_commits_names_no_head() {
    let script = "\
wf comment {item} \"nothing yet\"
wf work release --note \"stopping\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Nothing to name"]);
    start_session(&world, &item);
    world.ended_session().await;
    let events = logged_events(&world);
    assert!(!events.iter().any(|event| {
        matches!(&event.content.body, EventBody::Commented(comment) if comment.head.is_some())
            || matches!(&event.content.body, EventBody::SessionEnded(ended) if ended.head.is_some())
    }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_starting_daemon_removes_stray_repositories_and_caches_over_the_budget() {
    let script = "\
sh echo wip > wip.txt && git add wip.txt && git commit -q -m wip && mkdir target && echo built > target/app
wf work release --note \"later\"
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Open with an agent repository"]);
    start_session(&world, &item);
    world.ended_session().await;
    let agent_repository = PathBuf::from(world.wf.run(&["task", "path", short(&item)]).trim());
    let repositories = agent_repository.parent().unwrap().to_path_buf();
    let stray_checkout = repositories.join("stray-12345678");
    std::fs::create_dir_all(stray_checkout.join(".git")).unwrap();
    let stray_directory = repositories.join("stray-supervise");
    std::fs::create_dir_all(&stray_directory).unwrap();
    world.machine_config("[storage]\nbudget = \"0B\"\ncaches = [\"target\"]\n");

    world.restart().await;
    world
        .wait("the strays and the cache gone", |_| {
            !stray_checkout.exists()
                && !stray_directory.exists()
                && !agent_repository.join("target").exists()
        })
        .await;
    world
        .wait("the daemon to report what is left of the caches", |world| {
            let status: serde_json::Value =
                serde_json::from_str(&world.wf.run(&["status", "--json"])).unwrap();
            status["data"]["caches"] == serde_json::json!({"used_bytes": 0, "budget_bytes": 0})
        })
        .await;
    assert!(
        agent_repository.join("wip.txt").is_file(),
        "an open item keeps its agent repository"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_prepare_command_runs_once_in_a_new_agent_repository_with_the_agents_environment() {
    let world = World::new("wf work release --note \"later\"\n").await;
    world.machine_config(
        "[environment]\nset = { MARK = \"from the config\" }\n\
         [prepare]\nrun = [\"sh\", \"-c\", \"echo \\\"$MARK, ${WF_CHECK_DIRECTORY##*/}\\\" >> prepared.txt\"]\n",
    );
    let item = world.wf.add(&["--title", "Prepared"]);
    start_session(&world, &item);
    world.ended_session().await;
    let prepared =
        PathBuf::from(world.wf.run(&["task", "path", short(&item)]).trim()).join("prepared.txt");
    assert_eq!(
        std::fs::read_to_string(&prepared).unwrap(),
        "from the config, check\n"
    );

    start_session(&world, &item);
    world
        .wait("the second session to end", |world| {
            world
                .sessions()
                .iter()
                .all(|session| session["status"] != "live")
        })
        .await;
    assert_eq!(
        std::fs::read_to_string(&prepared).unwrap(),
        "from the config, check\n",
        "the repository the second session continues is not prepared again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_prepare_command_that_fails_fails_the_session_with_the_end_of_its_output() {
    let world = World::new("say never runs\n").await;
    world.machine_config("[prepare]\nrun = [\"sh\", \"-c\", \"echo no cache here; exit 3\"]\n");
    let item = world.wf.add(&["--title", "Unprepared"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "failed");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    let failure = comments(&shown)
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|note| note["text"].as_str())
        .find(|text| text.starts_with("The session failed"))
        .unwrap_or_else(|| panic!("no failure in {shown}"))
        .to_owned();
    assert!(failure.contains("exit status: 3"), "{failure}");
    assert!(failure.contains("no cache here"), "{failure}");
    let id = session["id"].as_str().unwrap();
    assert_eq!(world.wf(&["session", "show", id])["because"], failure);
    let shown = world.wf.run(&["session", "show", id]);
    assert!(shown.contains("because  The session failed"), "{shown}");
    assert!(shown.contains("no cache here"), "{shown}");

    world.machine_config("[prepare]\nrun = [\"touch\", \"prepared.txt\"]\n");
    start_agent(&world, &item).await;
    let prepared =
        PathBuf::from(world.wf.run(&["task", "path", short(&item)]).trim()).join("prepared.txt");
    assert!(prepared.is_file(), "the next start prepares the repository");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_returns_while_the_repository_is_prepared_and_a_stop_ends_the_preparing() {
    let world = World::new("say never runs\n").await;
    world.machine_config(
        "[prepare]\nrun = [\"sh\", \"-c\", \"touch preparing.txt; exec sleep 120\"]\n",
    );
    let item = world.wf.add(&["--title", "Slow to prepare"]);
    let session = start_session(&world, &item);
    assert_eq!(
        world.item(&item)["state"],
        "active",
        "the item is worked on from the start"
    );
    // The start does not wait for the repository either, so it may not be there yet.
    world
        .wait("the repository to be made", |world| {
            let mut path = world.wf.command(&["task", "path", short(&item)]);
            output(&mut path).status.success()
        })
        .await;
    let repository = PathBuf::from(world.wf.run(&["task", "path", short(&item)]).trim());
    world
        .wait("the prepare command to run", |_| {
            repository.join("preparing.txt").exists()
        })
        .await;
    let watched = world
        .wf
        .command(&["session", "watch", short(&session), "--no-follow"])
        .output()
        .unwrap();
    assert!(watched.status.success(), "{watched:?}");
    let said = String::from_utf8_lossy(&watched.stderr);
    assert!(said.contains("has not started yet"), "{said}");

    world.wf.run(&["session", "stop", short(&session)]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "cancelled");
    assert_eq!(world.item(&item)["state"], "open");
    world
        .wait("the repository of the stopped session to go", |_| {
            !repository.exists()
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_never_commits_or_submits_is_released_after_its_nudges() {
    let world = World::new("").await;
    let item = world.wf.add(&["--title", "Idle"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "released");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    let gave_up = comments(&shown).as_array().unwrap().iter().any(|note| {
        note["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Gave up"))
    });
    assert!(gave_up, "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_that_crashes_fails_the_session() {
    let world = World::new("crash\n").await;
    let item = world.wf.add(&["--title", "Crashy"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "failed");
    assert_eq!(world.item(&item)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_that_does_not_start_ends_the_session_for_the_machine() {
    let world = World::new("unstartable\n").await;
    let item = world
        .wf
        .add(&["--title", "Unreachable", "--recovery", "none"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(
        session["status"],
        "harness_unreachable",
        "{}",
        world.item(&item)
    );
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert_eq!(comments(&shown), Value::Array(Vec::new()), "{shown}");
    let entries = inbox(&world);
    let titles: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["kind"].as_str().unwrap(),
                entry["title"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        titles,
        [("machine_fault", "fake-coder cannot be reached")],
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_on_an_unknown_harness_is_one_machine_fault_and_no_start_attempt() {
    let world = World::new("turn\n").await;
    let first = world.wf.add(&["--title", "First"]);
    world.wf.add(&["--title", "Second"]);
    world.wf.run(&[
        "agent",
        "edit",
        "coder",
        "--harness",
        "claud-code",
        "--harness-unknown-here",
    ]);
    world.automate("coder", "work");
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&first), "no harness yet"]);
        })
        .await;
    assert!(world.sessions().is_empty(), "{:?}", world.sessions());
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["kind"], "machine_fault");
    assert_eq!(
        entries[0]["title"],
        "claud-code is not a harness wf knows how to start"
    );
    assert!(
        entries[0]["what"]
            .as_str()
            .unwrap()
            .contains("used by coder"),
        "{entries:?}"
    );

    world.wf.run(&[
        "agent",
        "edit",
        "coder",
        "--harness",
        "fake-coder",
        "--harness-unknown-here",
    ]);
    world
        .wait("the fault to clear and a session to start", |world| {
            !world.sessions().is_empty()
        })
        .await;
    assert!(inbox(&world).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_config_that_cannot_be_read_holds_every_agent_and_the_inbox_says_so_until_fixed()
{
    let world = World::new("turn\n").await;
    let item = world.wf.add(&["--title", "Held by the config"]);
    world.machine_config("allow_wrte = []\n");
    world.automate("coder", "work");
    world
        .dispatched(|world| {
            world
                .wf
                .run(&["comment", short(&item), "the config is broken"]);
        })
        .await;
    assert!(world.sessions().is_empty(), "{:?}", world.sessions());
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["kind"], "machine_fault");
    assert_eq!(entries[0]["title"], "The machine config cannot be read");
    let what = entries[0]["what"].as_str().unwrap();
    assert!(
        what.contains("config.toml:4: unknown field `allow_wrte`"),
        "{what}"
    );
    let status = world.wf.run(&["status"]);
    assert!(status.contains("1 waiting on you"), "{status}");

    world.machine_config("");
    world.wf.run(&["comment", short(&item), "fixed"]);
    world
        .wait("the fault to clear and a session to start", |world| {
            !world.sessions().is_empty()
        })
        .await;
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_config_that_cannot_be_read_is_told_of_once_with_the_last_notify_command() {
    let world = World::new("turn\n").await;
    let told = world.notify_to_file();
    let item = world.wf.add(&["--title", "Outlives the config"]);
    let comment = |text: &'static str| {
        let item = &item;
        move |world: &World| {
            world.wf.run(&["comment", short(item), text]);
        }
    };
    world.dispatched(comment("the config is read")).await;
    assert!(told_of(&told).is_empty(), "{:?}", told_of(&told));

    world.machine_config("allow_wrte = []\n");
    world.dispatched(comment("the config is broken")).await;
    world
        .wait("the broken config is told of", |_| {
            !told_of(&told).is_empty()
        })
        .await;
    world.dispatched(comment("it still is")).await;
    // Told of after the pass that would tell of the config again.
    world
        .wf
        .run(&["comment", short(&item), "Which one?", "--block"]);
    world
        .wait("the blocker is told of", |_| {
            told_of(&told)
                .iter()
                .any(|line| line.starts_with("blocker|"))
        })
        .await;
    let told = told_of(&told);
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(
        told[0].starts_with("machine_fault||fix the machine config")
            && told[0].contains("unknown field `allow_wrte`"),
        "{told:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_live_session_waits_over_a_restart_with_a_broken_machine_config_and_resumes_once_fixed() {
    let script = "\
say started
hang
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Survives a broken config"]);
    start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world.halt().await;
    world.machine_config("allow_wrte = []\n");
    world.start_again().await;
    world
        .wait("the session to wait for the config", |world| {
            world
                .log
                .contains("resumes once the machine config is fixed")
        })
        .await;
    let sessions = world.sessions();
    assert_eq!(sessions[0]["status"], "live", "{sessions:?}");
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["title"], "The machine config cannot be read");

    world.machine_config("");
    world
        .wf
        .run(&["comment", short(&item), "The config is fixed"]);
    let session = world.ended_session().await;
    assert_eq!(world.sessions().len(), 1, "the same session went on");
    assert_eq!(session["status"], "submitted", "{session}");
    assert!(
        world
            .transcript(&item)
            .contains("wf restarted while you were working"),
        "{}",
        world.transcript(&item)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lapsed_login_ends_sessions_for_the_machine_and_the_inbox_says_so_once() {
    let world = World::new("login\n").await;
    // Without a recovery level, one failure would leave the item to the principal.
    let item = world
        .wf
        .add(&["--title", "Logged out", "--recovery", "none"]);
    world.automate("coder", "work");
    let session = world.ended_session().await;
    assert_eq!(session["status"], "login_lapsed");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert_eq!(comments(&shown), Value::Array(Vec::new()), "{shown}");
    // A comment after the end wakes a dispatcher pass that sees it.
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "logged out"]);
        })
        .await;
    assert_eq!(
        world.sessions().len(),
        1,
        "the agent waits until it is time to try the harness again"
    );

    // Live sessions are listed first, so the one that ends is the one just started.
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "login_lapsed");
    let entries = inbox(&world);
    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| entry["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["machine_fault"], "{entries:?}");
    assert_eq!(entries[0]["title"], "The login of fake-coder has lapsed");
    assert!(
        entries[0]["what"]
            .as_str()
            .unwrap()
            .starts_with("log in to fake-coder again"),
        "{entries:?}"
    );
    let shown = world.wf.run(&["task", "show", short(&item)]);
    assert!(
        shown.contains("was ended by the machine: login lapsed → open"),
        "{shown}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_ends_the_session_for_the_machine_and_the_inbox_says_so() {
    let world = World::new("limit\n").await;
    let item = world.wf.add(&["--title", "Limited", "--recovery", "none"]);
    world.automate("coder", "work");
    let session = world.ended_session().await;
    assert_eq!(session["status"], "usage_limit");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert_eq!(comments(&shown), Value::Array(Vec::new()), "{shown}");
    // A comment after the end wakes a dispatcher pass that sees it.
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "limited"]);
        })
        .await;
    assert_eq!(world.sessions().len(), 1, "the agent waits for the harness");
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!(entries[0]["kind"], "machine_fault");
    assert_eq!(entries[0]["title"], "fake-coder hit its usage limit");
    assert!(
        entries[0]["what"]
            .as_str()
            .unwrap()
            .contains("tried again at"),
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_ends_the_session_for_the_machine_and_the_inbox_says_so_once() {
    // The first turn of the coder lasts until the disk is full; the next would nudge it.
    let script = "sh while [ ! -e \"$XDG_DATA_HOME/disk-full\" ]; do sleep 0.1; done\nturn\n";
    let world = World::new(script).await;
    let item = world
        .wf
        .add(&["--title", "Full disk", "--recovery", "none"]);
    start_session(&world, &item);

    // The disk fills while the turn runs: a write of the daemon fails for it, and so does the
    // probe that would tell there is space again.
    std::fs::create_dir_all(world.wf.data.join("workforce/.space-probe")).unwrap();
    assert!(world.daemon().write_failed(
        "a transcript",
        &std::io::Error::from(std::io::ErrorKind::StorageFull)
    ));
    std::fs::write(world.wf.data.join("disk-full"), "").unwrap();

    let session = world.ended_session().await;
    assert_eq!(session["status"], "no_space", "{}", world.item(&item));
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert_eq!(comments(&shown), Value::Array(Vec::new()), "{shown}");
    let entries = inbox(&world);
    let titles: Vec<(&str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry["kind"].as_str().unwrap(),
                entry["title"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        titles,
        [("machine_fault", "The disk is full")],
        "{entries:?}"
    );
    assert!(
        entries[0]["what"]
            .as_str()
            .unwrap()
            .contains("could not write a transcript"),
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_record_cannot_be_written_fails() {
    // The first turn takes the write permission of the directory the records of sessions are
    // kept in, beside the transcripts, as a full disk would; the next prompt cannot be recorded.
    /// Makes everything under the path writable again once it drops, also when the test fails, so
    /// that the directory can be removed.
    struct WritableAgain<'a>(&'a Path);
    impl Drop for WritableAgain<'_> {
        fn drop(&mut self) {
            let _ = Command::new("chmod")
                .args(["-R", "u+w"])
                .arg(self.0)
                .status();
        }
    }

    let world = World::new("sh chmod a-w ../../transcripts\nturn\n").await;
    let _writable_again = WritableAgain(world.wf.root.path());
    let item = world.wf.add(&["--title", "Full disk"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "failed");
    assert_eq!(world.item(&item)["state"], "open");
    let failed = comments(&world.item(&item))
        .as_array()
        .unwrap()
        .iter()
        .any(|note| {
            note["text"]
                .as_str()
                .is_some_and(|text| text.contains("cannot be written"))
        });
    assert!(failed, "{}", world.item(&item));
}

#[tokio::test(flavor = "multi_thread")]
async fn work_merges_while_the_principals_checkout_has_changes_and_wf_brings_it_in() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add hello"]);
    let file = world.wf.repository.join(".workforce.toml");
    let original = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{original}# edited by hand\n")).unwrap();
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted");
    // The next `wf` command fast-forwards the checkout, keeping the changes the merge leaves alone.
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    world.wf.run(&["status"]);
    assert!(world.wf.repository.join("hello.txt").is_file());
    assert!(
        std::fs::read_to_string(&file)
            .unwrap()
            .ends_with("# edited by hand\n")
    );
    assert!(
        comments(&world.item(&item))
            .as_array()
            .unwrap()
            .iter()
            .all(|note| !note["text"]
                .as_str()
                .is_some_and(|text| text.starts_with("Waiting to merge"))),
        "the merge waits for nobody"
    );
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_git_refuses_shows_as_stuck_and_is_tried_again() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add hello"]);
    // The merge moves the ref, which the lock refuses.
    let lock = world.bare().join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted");
    // The merge task tries after the session has ended.
    world
        .wait("the refused merge", |world| {
            comments(&world.item(&item))
                .as_array()
                .unwrap()
                .iter()
                .any(|note| {
                    note["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with("Could not merge "))
                })
        })
        .await;
    let shown = world.item(&item);
    assert_eq!(shown["state"], "merging", "not left active: {shown}");
    // It needs no review, and is marked as stuck; a script can tell it from work in review.
    let listed = |state: &str| world.wf.json(&["task", "list", "--state", state]);
    assert_eq!(listed("review"), serde_json::json!([]));
    assert_eq!(listed("merging")[0]["waiting"], "cannot_merge");
    // It waits on the principal until it merges.
    let waiting: Vec<_> = inbox(&world)
        .into_iter()
        .filter(|entry| entry["kind"] == "cannot_merge")
        .collect();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert!(
        waiting[0]["what"].as_str().unwrap().contains("main.lock"),
        "{waiting:?}"
    );

    // Tried again by itself, after its first wait.
    std::fs::remove_file(&lock).unwrap();
    world
        .wait("the merge tried again", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    let merged = common::output(
        Command::new("git")
            .args(["show", "main:hello.txt"])
            .current_dir(world.bare()),
    );
    assert!(merged.status.success(), "hello.txt is on main");
    assert!(
        inbox(&world)
            .iter()
            .all(|entry| entry["kind"] != "cannot_merge"),
        "merged, it waits no more"
    );
}

/// Makes `bare` sign merges with a fake gpg in `directory`, which fails with what the returned
/// file says for as long as it is there, as 1Password does while it is locked.
fn signer_that_fails_while_locked(bare: &Path, directory: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let locked = directory.join("locked");
    let program = directory.join("sign");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\n\
             if [ -e '{0}' ]; then cat '{0}' >&2; exit 1; fi\n\
             cat >/dev/null\n\
             printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake\\n-----END PGP SIGNATURE-----\\n'\n\
             printf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n",
            locked.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    git_in(bare, &["config", "commit.gpgsign", "true"]);
    git_in(bare, &["config", "gpg.format", "openpgp"]);
    git_in(
        bare,
        &["config", "gpg.program", &program.display().to_string()],
    );
    locked
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_in_the_dashboard_tries_a_merge_that_failed_again_at_once() {
    if common::terminal::skip_without_terminal() {
        return;
    }
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
";
    let mut setup = World::without_daemon(&[("coder", script)]);
    // Longer than the test runs: only the key can have the merge tried again.
    setup.intervals.retry_merge = Duration::from_secs(60 * 60);
    let world = setup.start_daemon().await;
    let locked = signer_that_fails_while_locked(&world.bare(), world.wf.root.path());
    std::fs::write(&locked, "the first reason").unwrap();
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world
        .wait("the merge that fails", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "cannot_merge")
        })
        .await;

    let mut dashboard = AtTerminal::spawn(world.wf.command(&[]));
    dashboard.wait_for("the first reason");
    dashboard.wait_for("t try merge");
    std::fs::write(&locked, "the second reason").unwrap();
    dashboard.press("t");
    dashboard.wait_for(&format!("trying to merge #{} now", short(&item)));
    dashboard.wait_for("the second reason");
    let cannot_merge = |world: &World| {
        inbox(world)
            .into_iter()
            .find(|entry| entry["kind"] == "cannot_merge")
            .map(|entry| entry["what"].as_str().unwrap().to_string())
    };
    // The reason is known a moment before the try is over.
    world
        .wait("the second try to be over", |world| {
            cannot_merge(world).is_some_and(|what| what.contains("it is tried again at "))
        })
        .await;
    let what = cannot_merge(&world).unwrap();
    assert!(what.contains("the second reason"), "{what}");
    assert!(what.contains("Failed 2 times"), "{what}");

    // The key is there again once that try is over.
    dashboard.wait_for("t try merge");
    std::fs::remove_file(&locked).unwrap();
    dashboard.press("t");
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    dashboard.wait_until("no merge to try", |screen| {
        !screen.contents().contains("t try merge")
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_left_live_by_an_earlier_daemon_is_interrupted_when_the_next_one_starts() {
    let setup = World::without_daemon(&[("coder", "")]);
    let item = setup.wf.add(&["--title", "Orphaned"]);
    {
        let data = wf_daemon::DataDir::new(setup.wf.data.join("workforce"));
        let mut workspace =
            wf_cli::workspace::Workspace::open(data, &setup.wf.repository, false).unwrap();
        let id = workspace.resolve_task(short(&item)).unwrap();
        workspace
            .author(wf_core::event::EventBody::SessionStarted(
                wf_core::event::SessionStarted {
                    agent: wf_core::name::AgentName::new("coder").unwrap(),
                    task: id,
                    role: wf_core::session::SessionRole::Work,
                },
            ))
            .unwrap();
        workspace
            .author(wf_core::event::EventBody::TaskMoved(
                wf_core::event::TaskMoved {
                    task: id,
                    to: wf_core::item::TaskState::Active,
                    by_session: None,
                    because: None,
                },
            ))
            .unwrap();
    }
    let world = setup.start_daemon().await;
    let session = world.ended_session().await;
    assert_eq!(session["status"], "interrupted");
    assert_eq!(world.item(&item)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_goes_on_in_its_conversation_after_the_daemon_restarts() {
    let script = "\
hold
say started
hang
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Survives a restart"]);
    world.wf.run(&["comment", short(&item), "In the brief"]);
    start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wait("the brief to be kept as told", |world| {
            agent_session_record(&world.wf.data)["told"]
                .as_array()
                .is_some_and(|told| told.len() == 1)
        })
        .await;
    world.wf.run(&["comment", short(&item), "Since the brief"]);
    world.restart().await;
    let session = world.ended_session().await;
    assert_eq!(world.sessions().len(), 1, "the same session went on");
    assert_eq!(session["status"], "submitted", "{session}");
    assert_eq!(session["model"], "fast", "the model is kept over a resume");
    let transcript = world.transcript(&item);
    assert!(
        transcript.contains("wf restarted while you were working"),
        "{transcript}"
    );
    assert!(
        transcript.contains("Written for you since:\n  - @ada (comment "),
        "{transcript}"
    );
    let (_, restarted) = transcript.split_once("wf restarted").unwrap();
    assert!(restarted.contains("): Since the brief"), "{transcript}");
    assert!(
        !restarted.contains("In the brief"),
        "the brief told it: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_opened_in_acp_v1_before_v2_was_the_default_resumes_in_v1() {
    let script = "\
say started
hang
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let mut world = World::new(script).await;
    world.machine_config("[acp]\nprotocol = \"v1\"\n");
    let item = world.wf.add(&["--title", "Opened in v1"]);
    let session = start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            sent_to_agent(world, &session, "session/prompt") == 1
        })
        .await;
    world.halt().await;
    // As the daemon before the change kept it: without the version, which was v1 by default.
    let path = agent_session_record_path(&world.wf.data);
    let mut record = agent_session_record(&world.wf.data);
    assert_eq!(record["protocol"], "v1");
    record.as_object_mut().unwrap().remove("protocol");
    std::fs::write(&path, record.to_string()).unwrap();
    world.machine_config("");
    world.start_again().await;
    let session = world.ended_session().await;
    assert_eq!(world.sessions().len(), 1, "the same session went on");
    assert_eq!(session["status"], "submitted", "{session}");
    assert_eq!(agent_session_record(&world.wf.data)["protocol"], "v1");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_does_not_understand_v2_fails_its_session_saying_how_to_go_back_to_v1() {
    let world = World::new("garble\n").await;
    let item = world.wf.add(&["--title", "Another draft"]);
    start_session(&world, &item);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "failed");
    let config = "`[acp.harness.fake-coder] protocol = \"v1\"`";
    let shown = world.wf.run(&["task", "show", short(&item)]);
    for said in ["fake-coder was spoken to in ACP v2", config] {
        assert!(shown.contains(said), "{shown}");
        assert!(world.log.contains(said), "the daemon log says {said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_harness_can_be_sent_back_to_acp_v1() {
    let world = World::new("").await;
    world.machine_config("[acp.harness.fake-coder]\nprotocol = \"v1\"\n");
    let item = world.wf.add(&["--title", "In v1"]);
    start_session(&world, &item);
    world.ended_session().await;
    assert!(world.log.contains("fake-coder speaks ACP v1"));
    assert_eq!(agent_session_record(&world.wf.data)["protocol"], "v1");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_in_a_prompt_the_agent_did_not_accept_before_a_restart_is_told_again() {
    // The agent neither takes the brief up nor answers it, as if the daemon stopped between
    // sending the prompt and the agent reading it. The restart prompt it then accepts only by
    // answering, a while after it submitted: the session is submitted before its turn ends.
    let script = "\
silent
sh echo done > a.txt && git add a.txt && git commit -q -m a
sh \"$WF_BIN\" work submit && sleep 1
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Told again"]);
    world.wf.run(&["comment", short(&item), "In the brief"]);
    start_session(&world, &item);
    world
        .wait("the brief to be sent", |world| {
            world
                .transcript(&item)
                .contains("You are the agent `coder`")
        })
        .await;
    world.restart().await;
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let transcript = world.transcript(&item);
    let (_, restarted) = transcript.split_once("wf restarted").unwrap();
    assert!(
        restarted.contains("): In the brief"),
        "the brief was not accepted: {transcript}"
    );
}

/// The record the daemon keeps of the one session's agent, somewhere under `data`.
fn agent_session_record(data: &Path) -> Value {
    let path = agent_session_record_path(data);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// Where the only session's record is kept, beside its transcript.
fn agent_session_record_path(data: &Path) -> PathBuf {
    fn find(directory: &Path) -> Option<PathBuf> {
        for entry in std::fs::read_dir(directory).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if let Some(found) = find(&path) {
                    return Some(found);
                }
            } else if path.to_string_lossy().ends_with(".agent-session.json") {
                return Some(path);
            }
        }
        None
    }
    find(data).expect("a session record")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_session_stays_parked_across_a_restart() {
    let script = "\
wf comment {item} \"which crate?\" --block
turn
say got {item}
wf work submit
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Waits over a restart"]);
    start_session(&world, &item);
    world
        .wait("the session to park", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    // A starting daemon removes stray repositories once it has resumed its sessions.
    let task_repository = PathBuf::from(world.wf.run(&["task", "path", short(&item)]).trim());
    let stray = task_repository.parent().unwrap().join("stray-12345678");
    std::fs::create_dir_all(&stray).unwrap();
    world.restart().await;
    world
        .wait("the restarted daemon to resume its sessions", |_| {
            !stray.exists()
        })
        .await;
    assert_eq!(world.sessions()[0]["status"], "parked");
    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    let session = world.ended_session().await;
    assert_eq!(world.sessions().len(), 1);
    assert_eq!(session["status"], "submitted", "{session}");
    let transcript = world.transcript(&item);
    assert!(
        transcript.contains("Written for you meanwhile:\n  - @ada (comment "),
        "the answer is named by its principal: {transcript}"
    );
    assert!(transcript.contains("): Use humantime"), "{transcript}");
    assert!(
        !transcript.contains("wf restarted while you were working"),
        "a parked session is told what it waited for, nothing else: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_written_for_a_working_session_is_told_once_at_the_end_of_its_turn_in_v1() {
    let script = "\
say started
tool wait
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
turn
say second
turn
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let world = World::new(script).await;
    world.machine_config("[acp]\nprotocol = \"v1\"\n");
    let item = world.wf.add(&["--title", "Told while working"]);
    let elsewhere = world.wf.add(&["--title", "Elsewhere"]);
    let bundle = world.wf.json(&["bundle", "add", "--title", "Plan"]);
    let bundle = bundle["id"].as_str().unwrap().to_string();
    let session = start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: use humantime"]);
    world.wf.run(&[
        "comment",
        short(&elsewhere),
        "@ada/coder this changes the API",
    ]);
    world.wf.run(&[
        "comment",
        short(&elsewhere),
        &format!("@ada/coder/{} and you", short(&session)),
    ]);
    world
        .wf
        .run(&["comment", short(&elsewhere), "not for coder"]);
    world
        .wf
        .run(&["comment", short(&bundle), "@ada/coder the plan changed too"]);
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    let transcript = world.transcript(&item);
    assert!(
        transcript.contains("Written for you during your turn:"),
        "{transcript}"
    );
    let on_elsewhere = format!("on #{} Elsewhere (comment ", short(&elsewhere));
    assert_eq!(transcript.matches(&on_elsewhere).count(), 2, "{transcript}");
    for told in [
        "): Change of plan: use humantime",
        "): @ada/coder this changes the API",
        "and you",
        "): @ada/coder the plan changed too",
    ] {
        assert_eq!(transcript.matches(told).count(), 1, "{told}: {transcript}");
    }
    assert!(!transcript.contains("not for coder"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submission_is_refused_with_what_was_written_during_its_turn_in_v1_and_then_goes_through()
{
    let script = "\
say started
tool wait
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
wf work submit
";
    let world = World::new(script).await;
    world.machine_config("[acp]\nprotocol = \"v1\"\n");
    let item = world
        .wf
        .add(&["--title", "Told at submit", "--body", "Use chrono."]);
    start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: mind the docs"]);
    world
        .wf
        .run(&["task", "edit", short(&item), "--body", "Use humantime."]);
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    // The transcript wraps what the agent's commands printed.
    let transcript = world.transcript(&item);
    let flat = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, refused) = flat
        .split_once("Your submission was not sent to review: this was written for you")
        .unwrap_or_else(|| panic!("the first submission is refused: {transcript}"));
    assert!(
        refused.contains("): Change of plan: mind the docs"),
        "{transcript}"
    );
    assert!(
        refused.contains(&format!(
            "@ada edited the body of #{}; it reads now: Use humantime.",
            short(&item)
        )),
        "{transcript}"
    );
    assert!(
        refused.contains(&format!("wf work submit: submitted #{}", short(&item))),
        "the second submission goes through: {transcript}"
    );
    assert_eq!(
        flat.matches("Change of plan").count(),
        1,
        "told once: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_working_session_is_told_in_its_turn_what_is_written_for_it() {
    let script = "\
say started
tool wait
await-prompt
say second
tool wait
await-prompt
say third
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let world = World::new(script).await;
    let item = world
        .wf
        .add(&["--title", "Told at once", "--body", "Use chrono."]);
    let session = start_session(&world, &item);
    world
        .wait("the turn to run", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: mind the docs"]);
    world
        .wait("the agent to go on with it", |world| {
            world.transcript(&item).contains("second")
        })
        .await;
    world
        .wf
        .run(&["task", "edit", short(&item), "--body", "Use humantime."]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    // The brief and the two; the submission is not refused, as nothing is untold.
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 3);
    let transcript = world.transcript(&item);
    let after = |text: &str| {
        let (_, after) = transcript
            .split_once(text)
            .unwrap_or_else(|| panic!("{text}: {transcript}"));
        after.to_string()
    };
    assert!(after("started").contains("This was written for you just now, while you work:"));
    assert!(after("): Change of plan: mind the docs").contains("second"));
    assert!(after("Use humantime.").contains("third"));
    assert!(!after("second").contains("Change of plan"), "{transcript}");
    assert!(!transcript.contains("not sent to review"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submission_is_refused_while_the_agent_holds_what_it_is_told_and_does_not_tell_it_too() {
    let script = "\
hold
say started
tool wait
await-prompt
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
turn
say read it
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Held"]);
    let session = start_session(&world, &item);
    world
        .wait("the turn to run", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: mind the docs"]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    let transcript = world.transcript(&item);
    let flat = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
    let (refused, told) = flat
        .split_once("): Change of plan: mind the docs")
        .unwrap_or_else(|| panic!("it is told: {transcript}"));
    assert!(
        refused.contains("it is on its way to you as a message"),
        "{transcript}"
    );
    assert!(told.contains("read it"), "{transcript}");
    assert!(!told.contains("Change of plan"), "told once: {transcript}");
    // Neither the end of the turn nor the refusal prompted it again.
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_agent_did_not_take_in_during_its_turn_is_told_after_a_restart() {
    let script = "\
hold
say started
tool wait
await-prompt
tool holds it
hang
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Dropped"]);
    start_session(&world, &item);
    world
        .wait("the turn to run", |world| {
            world.transcript(&item).contains("started")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: mind the docs"]);
    world
        .wait("the agent to hold what it is told", |world| {
            world.transcript(&item).contains("holds it")
        })
        .await;
    assert_eq!(
        agent_session_record(&world.wf.data)["told"],
        serde_json::json!([]),
        "not told before the agent took it in"
    );
    world.restart().await;
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");
    let transcript = world.transcript(&item);
    let (before, restarted) = transcript.split_once("wf restarted").unwrap();
    assert!(!before.contains("Change of plan"), "{transcript}");
    assert_eq!(
        restarted.matches("): Change of plan").count(),
        1,
        "{transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_waits_on_its_background_work_is_told_what_is_written_for_it() {
    let release = tempfile::tempdir().unwrap();
    let release = release.path().join("release");
    let world = World::new(&format!(
        "background {}\nsay Tests started.\nturn\nsay Changed.\nhang\n",
        until_released(&release)
    ))
    .await;
    let item = world.wf.add(&["--title", "Told in the background"]);
    start_session(&world, &item);
    world
        .wait("the daemon to wait on the background", |world| {
            world.log.contains("waiting on 1 in the background")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Change of plan: mind the docs"]);
    world
        .wait("the agent to go on with it", |world| {
            let transcript = world.transcript(&item);
            transcript.contains("): Change of plan") && transcript.contains("Changed.")
        })
        .await;
    assert!(!release.exists(), "the background work still runs");
    std::fs::write(&release, "").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_session_is_not_woken_by_what_is_written_for_it() {
    let script = "\
wf comment {item} \"which crate?\" --block
turn
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Parked"]);
    let session = start_session(&world, &item);
    world
        .wait("the session to park", |world| {
            world.log.contains(": parked")
        })
        .await;
    world.wf.run(&["comment", short(&item), "Still thinking"]);
    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 2);
    let transcript = world.transcript(&item);
    let (_, resumed) = transcript
        .split_once("What you were waiting for is resolved.")
        .unwrap();
    for told in ["): Still thinking", "): Use humantime"] {
        assert_eq!(resumed.matches(told).count(), 1, "{told}: {transcript}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_written_while_the_checks_run_is_told_before_the_session_ends() {
    let script = "\
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
turn
say still submitting
wf work submit
";
    let world = World::new(script).await;
    let go = world.wf.root.path().join("go");
    let (check, check_runs) = counted_check(
        &world,
        "waits",
        &format!("while [ ! -f \"{}\" ]; do sleep 0.1; done", go.display()),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Told after the checks"]);
    start_session(&world, &item);
    world
        .wait("the checks to run", |_| runs(&check_runs) == 1)
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Also update the changelog"]);
    std::fs::write(&go, "").unwrap();
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    let transcript = world.transcript(&item);
    let (_, told) = transcript
        .split_once("Your submission was not sent to review: this was written for you")
        .expect("the passed checks do not end the session while something is untold");
    assert!(
        told.contains("): Also update the changelog"),
        "{transcript}"
    );
    assert!(told.contains("still submitting"), "{transcript}");
    assert_eq!(runs(&check_runs), 1, "the same work is not checked twice");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_written_while_the_checks_run_is_told_after_a_restart() {
    let script = "\
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
turn
wf work submit
";
    let mut world = World::new(script).await;
    let go = world.wf.root.path().join("go");
    let (check, check_runs) = counted_check(
        &world,
        "waits",
        &format!("while [ ! -f \"{}\" ]; do sleep 0.1; done", go.display()),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Told over a restart"]);
    start_session(&world, &item);
    world
        .wait("the checks to run", |_| runs(&check_runs) == 1)
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Also update the changelog"]);
    world.restart().await;
    std::fs::write(&go, "").unwrap();
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "submitted", "{ended}");

    let transcript = world.transcript(&item);
    let (_, restarted) = transcript.split_once("wf restarted").unwrap();
    assert!(
        restarted.contains("): Also update the changelog"),
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("Also update the changelog").count(),
        1,
        "told once: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_agent_cannot_reopen_it_is_interrupted_after_a_restart() {
    let mut setup = World::without_daemon(&[("coder", "say started\nhang\n")]);
    setup.reopens = "";
    let mut world = setup.start_daemon().await;
    // In v2 the fake agent always offers to resume.
    world.machine_config("[acp]\nprotocol = \"v1\"\n");
    let item = world.wf.add(&["--title", "Lost on restart"]);
    let session = start_session(&world, &item);
    world
        .wait("the first turn", |world| {
            sent_to_agent(world, &session, "session/prompt") == 1
        })
        .await;
    world.restart().await;
    let session = world.ended_session().await;
    assert_eq!(session["status"], "interrupted", "{session}");
    assert_eq!(world.item(&item)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn sessions_need_a_known_agent_and_harness() {
    let world = World::new("").await;
    let item = world.wf.add(&["--title", "Anything"]);
    let message = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "ghost"]);
    assert!(message.contains("not an agent"), "{message}");
    world.wf.run(&[
        "agent",
        "add",
        "odd",
        "--harness",
        "unheard-of",
        "--harness-unknown-here",
    ]);
    let message = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "odd"]);
    assert!(
        message.contains("not one wf knows how to start"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocker_parks_the_session_until_it_is_resolved() {
    let script = "\
wf comment {item} \"which crate?\" --block
turn
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            !world.item(&item)["open"].as_array().unwrap().is_empty()
        })
        .await;
    assert_eq!(world.item(&item)["state"], "active");
    world
        .wait("the session to park", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    let live = world.wf.json(&["session", "list", "--live"]);
    assert_eq!(
        live.as_array().unwrap().len(),
        1,
        "parked sessions are live"
    );
    let inbox = inbox(&world);
    assert_eq!(
        inbox.len(),
        1,
        "no supervisor, so it waits on the principal"
    );
    assert_eq!(inbox[0]["kind"], "blocker");

    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    let session = world.ended_session().await;
    assert_eq!(world.sessions().len(), 1, "the same session continued");
    assert_eq!(session["status"], "submitted", "{session}");
    // The merge task merges after the session has ended.
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("Use humantime"), "{transcript}");
    let live = world.wf.json(&["session", "list", "--live"]);
    assert!(live.as_array().unwrap().is_empty(), "{live}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_resolves_its_own_blocker_and_submits_in_the_same_turn() {
    let script = "\
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf comment {item} \"which crate?\" --block
wf work submit
wf comment {item} \"humantime, it is in use already\" --resolve-blockers
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let transcript = unwrapped(&world.transcript(&item));
    assert!(transcript.contains("has open blockers"), "{transcript}");
    assert!(transcript.contains("resolve each yourself"), "{transcript}");
}

/// A transcript without the line breaks that fit it to the terminal.
fn unwrapped(transcript: &str) -> String {
    transcript.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Waits for the session on `item` to park, answers its blocker and waits for the work to be done.
async fn answer_once_parked(world: &World, item: &str) {
    world
        .wait("the session to park", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    assert_eq!(world.item(item)["state"], "active", "not in review");
    world.wf.run(&[
        "comment",
        short(item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    world
        .wait("the merge", |world| world.item(item)["state"] == "done")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submission_is_refused_while_the_question_of_its_agent_is_open() {
    let script = "\
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf comment {item} \"which crate?\" --block
wf work submit
turn
wf work submit
";
    let world = World::new(script).await;
    let (check, check_runs) = counted_check(&world, "counted", "true");
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    world
        .wait("the refusal", |world| {
            unwrapped(&world.transcript(&item)).contains("has open blockers")
        })
        .await;
    assert_eq!(runs(&check_runs), 0, "refused before any check runs");
    answer_once_parked(&world, &item).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_while_the_checks_run_keeps_the_work_from_review() {
    let script = "\
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
wf comment {item} \"which crate?\" --block
turn
say waiting
turn
wf work submit
";
    let world = World::new(script).await;
    let go = world.wf.root.path().join("go");
    let (check, check_runs) = counted_check(
        &world,
        "waits",
        &format!("while [ ! -f \"{}\" ]; do sleep 0.1; done", go.display()),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Ask late"]);
    start_session(&world, &item);
    world
        .wait("the question", |world| {
            !comments_with(world, &item, "blocker", "which crate?").is_empty()
        })
        .await;
    std::fs::write(&go, "").unwrap();
    world
        .wait("the session to be told", |world| {
            unwrapped(&world.transcript(&item)).contains("was not sent to review")
        })
        .await;
    answer_once_parked(&world, &item).await;
    assert_eq!(runs(&check_runs), 1, "the same work is not checked twice");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_principal_marks_mentions_read_and_a_later_one_still_waits() {
    let script = "\
wf comment {item} \"@ada the API changed\"
wf comment {item} \"@ada and the tests moved\"
wf comment {item} \"which crate?\" --block
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    let mentions = |world: &World| -> Vec<String> {
        inbox(world)
            .iter()
            .filter(|entry| entry["kind"] == "mention")
            .map(|entry| entry["what"].as_str().unwrap().to_string())
            .collect()
    };
    world
        .wait("the mentions and the blocker", |world| {
            mentions(world).len() == 2
                && inbox(world).iter().any(|entry| entry["kind"] == "blocker")
        })
        .await;
    world.wf.run(&["task", "show", short(&item)]);
    assert_eq!(
        mentions(&world).len(),
        2,
        "showing the item does not read them"
    );
    assert_eq!(
        world.wf.json(&["status"])["waiting_on_you"],
        1,
        "`wf status` counts the blocker, not the mentions: they hold nothing up"
    );
    let shown = comments(&world.item(&item));
    let first = shown[0]["id"].as_str().unwrap().to_string();
    assert_eq!(shown[0]["text"], "@ada the API changed");

    let read = world
        .wf
        .run(&["mentions", "read", short(&item), "--up-to", short(&first)]);
    assert!(read.contains(&format!("up to {}", &first[..4])), "{read}");
    let left = mentions(&world);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].contains("wf mentions read"), "{left:?}");

    world.wf.run(&["mentions", "read", short(&item)]);
    assert!(mentions(&world).is_empty());
    assert_eq!(
        inbox(&world)[0]["kind"],
        "blocker",
        "the blocker still waits: it is not a mention"
    );
    let error = world.wf.fail(&["mentions", "read", short(&item)]);
    assert!(error.contains("no mention waits"), "{error}");
    assert!(
        world
            .wf
            .run(&["mentions", "@ada"])
            .contains("Parse durations"),
        "`wf mentions` still lists where a principal is mentioned"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_principal_is_told_of_a_blocker_once_even_across_a_restart() {
    let mut world = World::new("wf comment {item} \"which crate?\" --block\n").await;
    let told = world.notify_to_file();
    let lines = |_: &World| told_of(&told);
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    world
        .wait("the blocker is told of", |world| lines(world).len() == 1)
        .await;
    let first = &lines(&world)[0];
    assert!(
        first.starts_with(&format!("blocker|{}|blocker ", short(&item)))
            && first.contains("--resolve"),
        "{first}"
    );

    // The halted daemon has let go of the store, so all it logs is in before `offset`.
    world.halt().await;
    let offset = world.log.len();
    world.start_again().await;
    // The restarted dispatcher's first pass tells of what waits and is not told of yet, so a
    // re-tell of the first blocker would be spawned before the second blocker exists.
    world
        .wait("the restarted dispatcher's first pass", |world| {
            world
                .log
                .after(offset)
                .contains("dispatched: waiting for a change")
        })
        .await;
    world
        .wf
        .run(&["comment", short(&item), "Which database?", "--block"]);
    world
        .wait("the second blocker is told of", |world| {
            lines(world).len() >= 2
        })
        .await;
    let told = lines(&world);
    assert_eq!(
        told.len(),
        2,
        "the first blocker is not told of again: {told:?}"
    );
    assert_eq!(told[0], *first);
    assert_ne!(told[1], *first, "the first blocker is told of again");
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_item_stops_its_session() {
    let world = World::new("wf comment {item} \"which crate?\" --block\n").await;
    let item = world.wf.add(&["--title", "Not needed after all"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            !world.item(&item)["open"].as_array().unwrap().is_empty()
        })
        .await;
    world
        .wf
        .run(&["task", "cancel", short(&item), "--note", "done elsewhere"]);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "cancelled", "{session}");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "cancelled");
    assert_eq!(
        shown["open"].as_array().unwrap().len(),
        1,
        "only the agent's own blocker: {shown}"
    );
}

/// An item never shows `open` while a session works on it: opening it leaves it active, and holding
/// it back as a draft stops the session as a cancel does.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_a_session_works_on_is_held_back_but_not_opened() {
    let world = World::new("wf comment {item} \"which crate?\" --block\n").await;
    let item = world.wf.add(&["--title", "Changed my mind"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            !world.item(&item)["open"].as_array().unwrap().is_empty()
        })
        .await;
    assert_eq!(
        world.wf.run(&["task", "open", short(&item)]),
        format!("#{} already active\n", short(&item))
    );
    assert_eq!(world.item(&item)["state"], "active");

    world.wf.run(&["task", "draft", short(&item)]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "cancelled", "{ended}");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "draft");
    assert_eq!(
        shown["open"].as_array().unwrap().len(),
        1,
        "only the agent's own blocker: {shown}"
    );
    world.wf.run(&["task", "open", short(&item)]);
    assert_eq!(world.item(&item)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_waits_too_long_for_an_answer_times_out() {
    let script = "wf comment {item} \"anyone there?\" --block\n";
    let world = World::new(script).await;
    world
        .wf
        .run(&["agent", "edit", "coder", "--park-timeout", "1s"]);
    let item = world.wf.add(&["--title", "Waits"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "timed_out", "{session}");
    assert_eq!(world.item(&item)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_runs_too_long_is_cancelled_and_times_out() {
    let world = World::new("hang\n").await;
    world
        .wf
        .run(&["agent", "edit", "coder", "--max-duration", "1s"]);
    let item = world.wf.add(&["--title", "Slow"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "timed_out", "{session}");
    assert_eq!(world.item(&item)["state"], "open");
}

/// A session whose time is up as its first turn begins: the cancel comes right after the turn
/// is asked for, and ends it at once rather than after the grace for a cancelled turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_time_is_up_as_its_turn_begins_is_cancelled_at_once() {
    let world = World::new("hang\n").await;
    world
        .wf
        .run(&["agent", "edit", "coder", "--max-duration", "1ms"]);
    for round in 0..5 {
        let item = world.wf.add(&["--title", &format!("Slow {round}")]);
        start_session(&world, &item);
        world
            .wait("the session to time out", |world| {
                world
                    .sessions()
                    .iter()
                    .filter(|session| session["status"] == "timed_out")
                    .count()
                    > round
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn submitting_without_commits_finishes_the_item_and_leaves_no_branch() {
    let world = World::new("wf work submit --note \"Nothing to change\"\n").await;
    let item = world
        .wf
        .add(&["--title", "Check the parser", "--review", "none"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted");
    assert_eq!(world.item(&item)["state"], "done");
    world.no_task_branches().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_a_session_whose_note_is_written_already_does_not_write_it_again() {
    // The note is written already, as an earlier try that failed at the end of the session
    // leaves it: ending the session does not write it again.
    let script = "\
wf comment {item} \"Nothing to change\"
wf work submit --note \"Nothing to change\"
";
    let world = World::new(script).await;
    let item = world
        .wf
        .add(&["--title", "Check the parser", "--review", "none"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    assert_eq!(world.item(&item)["state"], "done");
    assert_eq!(
        comments_with(&world, &item, "comment", "Nothing to change").len(),
        1,
        "{}",
        world.item(&item)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_note_of_an_earlier_session_with_the_same_text_does_not_count_for_the_next() {
    // Both sessions give up with the same text, written as the daemon, which carries no
    // session: the second still writes its own.
    let world = World::new("").await;
    let item = world.wf.add(&["--title", "Idle"]);
    for expected in 1..=2 {
        start_session(&world, &item);
        world
            .wait("the session to give up", |world| {
                let gave_up = |text: &str| text.starts_with("Gave up");
                comments(&world.item(&item))
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|note| note["text"].as_str().is_some_and(gave_up))
                    .count()
                    == expected
            })
            .await;
        world
            .wait("the session to end", |world| {
                world.sessions().iter().all(|s| s["status"] != "live")
            })
            .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ending_a_session_whose_item_is_in_the_target_state_already_still_ends_it() {
    // The item is done before the session submits: the move that follows is skipped.
    let script = "\
wf task done {item}
wf work submit --note \"Already done\"
";
    let world = World::new(script).await;
    let item = world
        .wf
        .add(&["--title", "Check the parser", "--review", "none"]);
    start_session(&world, &item);
    world
        .wait("the session to end", |world| {
            world.sessions().iter().all(|s| s["status"] != "live")
        })
        .await;
    assert_eq!(world.item(&item)["state"], "done");
}

/// An agent that submits twice once the write is armed: the second submission is the retry of
/// the first when that failed.
const SUBMIT_TWICE_WHEN_ARMED: &str = "\
sh while [ ! -e \"$XDG_DATA_HOME/armed\" ]; do sleep 0.1; done
wf work submit --note \"Nothing to change\"
wf work submit --note \"Nothing to change\"
";

async fn submit_with_a_failing_write(failing: fn(&EventBody) -> bool) -> (World, String) {
    let world = World::new(SUBMIT_TWICE_WHEN_ARMED).await;
    let item = world
        .wf
        .add(&["--title", "Check the parser", "--review", "none"]);
    start_session(&world, &item);
    world.daemon().fail_next_write(failing);
    std::fs::write(world.wf.data.join("armed"), "").unwrap();
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    (world, item)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submission_whose_end_failed_to_be_written_is_finished_by_the_retry() {
    // The note and the move are written, then the end is not: the retry writes neither again.
    let (world, item) =
        submit_with_a_failing_write(|body| matches!(body, EventBody::SessionEnded(_))).await;
    let shown = world.item(&item);
    assert_eq!(shown["state"], "done", "{shown}");
    assert_eq!(
        comments_with(&world, &item, "comment", "Nothing to change").len(),
        1,
        "{shown}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_submission_whose_move_failed_to_be_written_is_finished_by_the_retry() {
    // The move fails before the end is written: the session stays live, and the retry writes
    // the move and the end, and the note only once.
    let (world, item) =
        submit_with_a_failing_write(|body| matches!(body, EventBody::TaskMoved(_))).await;
    let shown = world.item(&item);
    assert_eq!(shown["state"], "done", "{shown}");
    assert_eq!(
        comments_with(&world, &item, "comment", "Nothing to change").len(),
        1,
        "{shown}"
    );
}

const COMMIT_AND_SUBMIT: &str = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
";

#[tokio::test(flavor = "multi_thread")]
async fn an_auto_agent_takes_the_ready_items_one_after_the_other() {
    let script = "\
sh f=$(date +%N).txt && echo hi > $f && git add $f && git commit -q -m work
wf work submit
";
    let world = World::new(script).await;
    world.automate("coder", "work");
    world.wf.run(&["device", "edit", "--agent", "coder=1"]);
    let first = world.wf.add(&["--title", "First"]);
    let second = world.wf.add(&["--title", "Second"]);
    world.sessions_ended(&["coder submitted"]).await;
    world.sessions_ended(&["coder submitted"; 2]).await;
    world
        .wait("both items done", |world| {
            world.item(&first)["state"] == "done" && world.item(&second)["state"] == "done"
        })
        .await;
    let sessions = world.sessions();
    assert_eq!(sessions.len(), 2);
    assert!(
        sessions
            .iter()
            .all(|session| session["status"] == "submitted")
    );
    // What the daemon does by itself is not written in the name of the principal.
    let log = world.wf.run(&["log"]);
    for kind in ["SessionStarted", "Merged", "TaskMoved"] {
        let lines: Vec<&str> = log.lines().filter(|line| line.contains(kind)).collect();
        assert!(!lines.is_empty(), "{kind}: {log}");
        assert!(
            lines.iter().all(|line| line.contains("@daemon")),
            "{lines:?}"
        );
    }
}

/// The agent is idle and starts by itself, so it would take a task that is ready even for a moment.
#[tokio::test(flavor = "multi_thread")]
async fn no_session_starts_on_a_task_added_to_a_draft_bundle_or_with_a_dependency_to_wait_for() {
    let world = World::new("hang\n").await;
    world.automate("coder", "work");
    world.wf.run(&[
        "device",
        "edit",
        "--agent",
        "coder=9",
        "--max-sessions",
        "9",
    ]);
    let bundle = world.wf(&["bundle", "add", "--draft", "--title", "Planned"]);
    let bundle = short(bundle["id"].as_str().unwrap()).to_string();
    let member = world.wf.add(&["--title", "Member", "--bundle", &bundle]);
    let dependent = world
        .wf
        .add(&["--title", "Dependent", "--depends-on", short(&member)]);
    let events = logged_events(&world);
    for task in [&member, &dependent] {
        let created = events
            .iter()
            .position(|event| event.id().to_string() == **task)
            .expect("a task is named by the event that created it");
        let later = events[created + 1..]
            .iter()
            .filter(|event| {
                matches!(
                    event.content.body,
                    EventBody::TaskEdited(_) | EventBody::TaskLinked(_)
                )
            })
            .count();
        assert_eq!(later, 0, "one event creates the task where it belongs");
    }
    world
        .dispatched(|world| {
            world.wf.run(&["comment", &bundle, "wake the dispatcher"]);
        })
        .await;
    assert!(world.sessions().is_empty());
    assert_eq!(world.item(&member)["readiness"], "held");
    assert_eq!(world.item(&dependent)["readiness"], "blocked");

    world.wf.run(&["bundle", "open", &bundle]);
    world
        .wait("a session on the member", |world| {
            world.item(&member)["state"] == "active"
        })
        .await;
    assert_eq!(world.item(&dependent)["readiness"], "blocked");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_started_for_agents_the_device_does_not_host() {
    let world = World::new(COMMIT_AND_SUBMIT).await;
    world.automate("coder", "work");
    // Defining an automatic agent hosts it here; hosting only another agent takes it away again.
    world
        .wf
        .run(&["device", "edit", "--agent", "someone-else=1"]);
    let item = world.wf.add(&["--title", "Unhosted"]);
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "not hosted here"]);
        })
        .await;
    assert!(world.sessions().is_empty());
    assert_eq!(world.item(&item)["state"], "open");

    world.wf.run(&["device", "edit", "--agent", "coder=1"]);
    world.ended_session().await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
}

/// `wf hold --stop` stops what runs here and the dispatcher starts nothing while it stands; a
/// session started by hand still starts, and `wf resume` lets the dispatcher go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_starts_nothing_until_it_is_lifted_and_stop_ends_what_runs() {
    let world = World::new("hang\n").await;
    world.automate("coder", "work");
    world.wf.run(&[
        "device",
        "edit",
        "--agent",
        "coder=2",
        "--max-sessions",
        "2",
    ]);
    let first = world.wf.add(&["--title", "Running"]);
    world
        .wait("a session working on it", |world| {
            world.item(&first)["state"] == "active"
        })
        .await;

    let held = world
        .wf
        .run(&["hold", "--note", "the release is cut", "--stop"]);
    assert!(held.contains("held the workforce"), "{held}");
    assert!(held.contains("stopped 1 session of this machine"), "{held}");
    assert_eq!(world.ended_session().await["status"], "cancelled");
    assert_eq!(
        comments(&world.item(&first)),
        serde_json::json!([]),
        "the hold keeps the item, not a blocker"
    );
    let second = world.wf.add(&["--title", "Waiting"]);
    world
        .dispatched(|world| {
            world
                .wf
                .run(&["comment", short(&second), "wake the dispatcher"]);
        })
        .await;
    assert_eq!(world.sessions().len(), 1, "nothing started under the hold");
    assert_eq!(world.item(&first)["readiness"], "held");

    start_session(&world, &second);
    assert_eq!(world.sessions().len(), 2, "a start by hand still starts");

    let resumed = world.wf.run(&["resume"]);
    assert!(
        resumed.contains("lifted the hold on the workforce"),
        "{resumed}"
    );
    world
        .wait("the dispatcher to start the first again", |world| {
            world.sessions().len() == 3
        })
        .await;
}

/// The blockers on `item` that wait on the principal, as `wf inbox` lists them.
fn blockers_in_inbox(world: &World, item: &str) -> Vec<Value> {
    inbox(world)
        .into_iter()
        .filter(|entry| entry["kind"] == "blocker" && entry["item"] == item)
        .collect()
}

/// Waits for the live session of `role`, stops it, and returns what `wf session stop` answers.
async fn stop_live(world: &World, role: &str, note: Option<&str>) -> Value {
    let live = |world: &World| {
        world
            .sessions()
            .into_iter()
            .find(|session| session["role"] == role && session["status"] == "live")
    };
    world
        .wait(&format!("a live {role} session"), |world| {
            live(world).is_some()
        })
        .await;
    let session = live(world).unwrap();
    let mut args = vec!["session", "stop", short(session["id"].as_str().unwrap())];
    if let Some(note) = note {
        args.extend(["--note", note]);
    }
    world.wf.json(&args)
}

/// The blocker that `stopped`, an answer of `wf session stop`, says holds the item, after checking
/// that it names the way on.
fn blocker_left(stopped: &Value, item: &str) -> String {
    let blocker: String = stopped["event"].as_str().unwrap().chars().take(4).collect();
    let message = stopped["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "wf comment {} \"...\" --resolve {blocker}",
            short(item)
        )),
        "{message}"
    );
    blocker
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_item_waits_for_the_answer_to_its_blocker_which_the_next_session_reads() {
    let world = World::new("hang\n").await;
    world.automate("coder", "work");
    let item = world.wf.add(&["--title", "Parse durations"]);
    let stopped = stop_live(&world, "work", Some("wrong crate")).await;
    let blocker = blocker_left(&stopped, &item);

    let shown = world.item(&item);
    assert_eq!(shown["state"], "open");
    assert_eq!(shown["readiness"], "blocked");
    let written = comments(&shown);
    let text = written[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("@ada stopped the work session") && text.ends_with(": wrong crate"),
        "{text}"
    );
    assert_eq!(blockers_in_inbox(&world, &item).len(), 1);
    let kinds: Vec<Value> = world
        .wf(&["log", short(&item)])
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].clone())
        .collect();
    let place = |kind: &str| kinds.iter().position(|found| found == kind).unwrap();
    assert_eq!(
        place("Commented").abs_diff(place("SessionEnded")),
        2,
        "the blocker, the move to open, then the end: {kinds:?}"
    );

    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "a plain comment"]);
        })
        .await;
    assert_eq!(world.sessions().len(), 1, "nothing starts on it");
    let refused = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "coder"]);
    assert!(refused.contains("a blocker on it is open"), "{refused}");

    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve",
        &blocker,
    ]);
    world
        .wait("the next session to read the answer", |world| {
            world.sessions().len() == 2
                && world
                    .wf
                    .run(&["session", "watch", short(&item), "--no-follow", "--full"])
                    .contains("Use humantime")
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_review_is_not_started_again_until_its_blocker_is_resolved() {
    let world = review_world(ADD_HELLO, "hang\n").await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "standard"]);
    let stopped = stop_live(&world, "review", None).await;
    let blocker = blocker_left(&stopped, &item);
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "a plain comment"]);
        })
        .await;
    assert_eq!(world.sessions().len(), 2, "the work and one review");
    let refused = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "reviewer"]);
    assert!(
        refused.contains("was stopped") && refused.contains(&blocker),
        "{refused}"
    );

    world
        .wf
        .run(&["comment", short(&item), "Go on", "--resolve", &blocker]);
    world
        .wait("the review to start again", |world| {
            world.sessions().len() == 3
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopped_supervision_is_not_started_again_and_no_supervisor_answers_the_stop() {
    let coder = "wf comment {item} \"which crate?\" --block\n";
    let world = World::agents(&[("coder", coder), ("supervisor", "hang\n")]).await;
    world.automate("supervisor", "supervise");
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "supervisor=1",
    ]);
    let item = world.wf.add(&["--title", "Parse durations"]);
    world
        .wf
        .run(&["session", "start", short(&item), "--agent", "coder"]);
    let stopped = stop_live(&world, "supervise", None).await;
    let blocker = blocker_left(&stopped, &item);
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "a plain comment"]);
        })
        .await;
    assert_eq!(world.sessions().len(), 2, "the work and one supervision");

    world
        .wf
        .run(&["comment", short(&item), "--resolve", &blocker]);
    world
        .wait("the supervision to start again", |world| {
            world.sessions().len() == 3
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_answers_the_blocker_of_a_coder_and_the_coder_goes_on() {
    let coder = "\
wf comment {item} \"which crate?\" --block
turn
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let supervisor = "wf comment {item} \"Use humantime\" --resolve-blockers\n";
    let world = World::agents(&[("coder", coder), ("supervisor", supervisor)]).await;
    world.automate("coder", "work");
    world.automate("supervisor", "supervise");
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "supervisor=1",
    ]);
    let item = world.wf.add(&["--title", "Parse durations"]);
    world
        .wait("the answer", |world| {
            ended_as(world, "supervise", "supervised") == 1
        })
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    let mut statuses: Vec<String> = world
        .sessions()
        .iter()
        .map(|session| format!("{} {}", session["role"], session["status"]))
        .collect();
    statuses.sort();
    assert_eq!(
        statuses,
        ["\"supervise\" \"supervised\"", "\"work\" \"submitted\""]
    );
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("Use humantime"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_that_answers_more_blockers_than_its_nudges_one_at_a_time_is_not_released() {
    // The first turn lasts until every blocker is answered. The agent takes no answer in while it
    // waits, so its first submission may be refused; by the next turn it was told all of them.
    let coder = "\
wf comment {item} \"first?\" --block
wf comment {item} \"second?\" --block
wf comment {item} \"third?\" --block
wf comment {item} \"fourth?\" --block
wf comment {item} \"fifth?\" --block
sh while [ ! -f \"$XDG_DATA_HOME/answered\" ]; do sleep 0.1; done
wf work submit
turn
wf work submit
";
    let answer_one = "sh $WF_BIN comment {item} Yes \
                      $($WF_BIN work brief | grep -o -e '--resolve [a-z0-9]*' | head -n 1)\n";
    let supervisor = [answer_one; 5].join("turn\n");
    let world = World::agents(&[("coder", coder), ("supervisor", &supervisor)]).await;
    world.automate("coder", "work");
    world.automate("supervisor", "supervise");
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "supervisor=1",
    ]);
    let item = world.wf.add(&["--title", "Ask a lot"]);
    for answered in 1..=5 {
        world
            .wait(&format!("blocker {answered} to be answered"), |world| {
                ended_as(world, "supervise", "supervised") >= answered
            })
            .await;
    }
    std::fs::write(world.wf.data.join("answered"), "").unwrap();
    world
        .wait("the work to be submitted", |world| {
            ended_as(world, "work", "submitted") == 1
        })
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    // Each answer ends its session, and the next blocker gets a new one.
    assert_eq!(ended_as(&world, "supervise", "supervised"), 5);
    assert_eq!(ended_as(&world, "supervise", "released"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_that_answers_nothing_is_released_after_its_nudges() {
    let coder = "wf comment {item} \"which crate?\" --block\n";
    let world = World::agents(&[("coder", coder), ("supervisor", "")]).await;
    world.automate("coder", "work");
    world.automate("supervisor", "supervise");
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "supervisor=1",
    ]);
    let item = world.wf.add(&["--title", "Parse durations"]);
    world
        .wait("the supervisor to be released", |world| {
            ended_as(world, "supervise", "released") >= 1
        })
        .await;
    let shown = world.item(&item);
    let gave_up = comments(&shown).as_array().unwrap().iter().any(|note| {
        note["text"]
            .as_str()
            .is_some_and(|text| text.starts_with("Gave up"))
    });
    assert!(gave_up, "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_diagnosis_comes_before_the_retry_and_the_principal_decides_after() {
    let coder = "wf work release --note \"npm cannot reach the registry\"\n";
    let doctor = "wf comment {item} \"The sandbox blocks the registry; vendor the package\"\n";
    let world = World::agents(&[("coder", coder), ("doctor", doctor)]).await;
    world.automate("coder", "work");
    world.automate("doctor", "diagnose");
    world
        .wf
        .run(&["agent", "edit", "doctor", "--capability", "review"]);
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "doctor=1",
    ]);
    let item = world
        .wf
        .add(&["--title", "Install the parser", "--recovery", "diagnose"]);
    world
        .wait("the first release", |world| {
            ended_as(world, "work", "released") == 1
        })
        .await;
    world
        .wait("the diagnosis", |world| {
            ended_as(world, "diagnose", "diagnosed") == 1
        })
        .await;
    world
        .wait("the item left to the principal", |world| {
            world
                .wf
                .json(&["inbox"])
                .as_array()
                .is_some_and(|entries| entries.iter().any(|entry| entry["kind"] == "recovery"))
        })
        .await;
    let mut statuses: Vec<String> = world
        .sessions()
        .iter()
        .map(|session| format!("{} {}", session["role"], session["status"]))
        .collect();
    statuses.sort();
    assert_eq!(
        statuses,
        [
            "\"diagnose\" \"diagnosed\"",
            "\"work\" \"released\"",
            "\"work\" \"released\""
        ]
    );
    let shown = world.wf.run(&["task", "show", short(&item)]);
    assert!(shown.contains("vendor the package"), "{shown}");
    assert!(
        shown.contains("! 2 sessions failed · last @ada/coder/")
            && shown.contains(" released: comment with what to do differently"),
        "{shown}"
    );
    let status = world.wf.json(&["status"]);
    assert_eq!(status["daemon"], true);
    assert_eq!(
        status["after_failures"].as_array().unwrap().len(),
        1,
        "{status}"
    );
    assert!(
        status["next"].as_str().unwrap().contains("wf inbox"),
        "{status}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_supervisor_escalates_a_blocker_to_the_principal() {
    // The turn ends only once the escalation came: one that comes just as the turn ends would start
    // another, which submits before the principal answered.
    let coder = "\
wf comment {item} \"is this still wanted?\" --block
await-prompt
turn
sh echo done > a.txt && git add a.txt && git commit -q -m a
wf work submit
";
    let supervisor = "wf comment {item} \"@ada this is about intent\" --block --resolve-blockers\n";
    let world = World::agents(&[("coder", coder), ("supervisor", supervisor)]).await;
    world.automate("coder", "work");
    world.automate("supervisor", "supervise");
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "supervisor=1",
    ]);
    let item = world.wf.add(&["--title", "Parse durations"]);
    world
        .wait("the escalation in the inbox", |world| {
            inbox(world).iter().any(|entry| entry["kind"] == "blocker")
        })
        .await;
    assert_ne!(world.item(&item)["state"], "done");
    world
        .wf
        .run(&["comment", short(&item), "Yes, go on", "--resolve-blockers"]);
    world
        .wait("the work to be submitted", |world| {
            ended_as(world, "work", "submitted") == 1
        })
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_items_an_agent_would_be_given_are_listed_for_it() {
    let world = World::new("").await;
    // On a harness this machine does not know, so the dispatcher starts nothing while it is
    // listed: a started item is not ready any more.
    world.wf.run(&[
        "agent",
        "edit",
        "coder",
        "--harness",
        "unknown-here",
        "--harness-unknown-here",
    ]);
    world.automate("coder", "work");
    world.wf.add(&["--title", "Plain"]);
    world
        .wf
        .add(&["--title", "Needs a gpu", "--requires", "gpu"]);
    world.wf.run(&["device", "edit", "--hardware", "linux"]);
    let listed = world.wf(&["task", "list", "--ready", "--for", "coder"]);
    let titles: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Plain"]);
    let message = world
        .wf
        .fail(&["task", "list", "--ready", "--for", "ghost"]);
    assert!(message.contains("not an agent of yours"), "{message}");
}

/// The lines the notify command of [`World::notify_to_file`] wrote.
fn told_of(file: &Path) -> Vec<String> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// A coder and a reviewer, both started by the dispatcher.
async fn review_world(coder: &str, reviewer: &str) -> World {
    let world = World::agents(&[("coder", coder), ("reviewer", reviewer)]).await;
    world.automate("coder", "work");
    // The reviewer only reviews: an item that arrives while a pass of the dispatcher is past the
    // coder would otherwise be worked on by the reviewer.
    world.wf.run(&[
        "agent",
        "edit",
        "reviewer",
        "--start",
        "auto",
        "--role",
        "review",
        "--capability",
        "review",
        "--capability",
        "strong-model",
    ]);
    world.wf.run(&[
        "device",
        "edit",
        "--max-sessions",
        "2",
        "--agent",
        "coder=1",
        "--agent",
        "reviewer=1",
    ]);
    world
}

/// How many sessions of `role` have `status`.
fn ended_as(world: &World, role: &str, status: &str) -> usize {
    world
        .sessions()
        .iter()
        .filter(|session| session["role"] == role && session["status"] == status)
        .count()
}

fn statuses(world: &World) -> Vec<String> {
    let mut sessions = world.sessions();
    sessions.reverse();
    sessions
        .iter()
        .map(|session| {
            format!(
                "{} {}",
                session["agent"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap(),
                session["status"].as_str().unwrap()
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn work_approved_by_a_reviewer_agent_is_merged() {
    let world = review_world(
        COMMIT_AND_SUBMIT,
        "wf review --approve --note \"looks good\"\n",
    )
    .await;
    let item = world.wf.add(&["--title", "Add hello", "--review", "light"]);
    world.sessions_ended(&["coder submitted"]).await;
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed"])
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    let shown = world.item(&item);
    assert_eq!(shown["review_status"]["status"], "merged", "{shown}");
    assert!(
        comments(&shown)
            .as_array()
            .unwrap()
            .iter()
            .any(|note| note["kind"] == "comment" && note["text"] == "looks good")
    );
    assert_eq!(statuses(&world), ["coder submitted", "reviewer reviewed"]);

    world.pull();
    assert!(world.wf.repository.join("hello.txt").is_file());
    world.no_task_branches().await;
    let bare = world.bare();
    // The reviewer's checkout goes once its harness has closed.
    world
        .wait("only the bare repository left", |_| {
            git_in(&bare, &["worktree", "list"]).lines().count() == 1
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requested_changes_lead_to_a_second_session_on_the_same_branch() {
    let coder = "\
sh if [ -f hello.txt ]; then echo test > test.txt && git add test.txt && git commit -q -m test && \"$WF_BIN\" comment {item} \"added one\" --resolve-change-requests; else echo hi > hello.txt && git add hello.txt && git commit -q -m hello; fi
wf work submit
";
    let reviewer = "\
sh if [ -f test.txt ]; then \"$WF_BIN\" review --approve; else \"$WF_BIN\" comment {item} \"add a test\" --request-change && \"$WF_BIN\" review --request-changes; fi
";
    let world = review_world(coder, reviewer).await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "standard"]);
    world.sessions_ended(&["coder submitted"]).await;
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed"])
        .await;
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed", "coder submitted"])
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(
        statuses(&world),
        [
            "coder submitted",
            "reviewer reviewed",
            "coder submitted",
            "reviewer reviewed"
        ]
    );
    world.pull();
    let repository = &world.wf.repository;
    assert!(repository.join("hello.txt").is_file() && repository.join("test.txt").is_file());

    let mut sessions = world.sessions();
    sessions.reverse();
    let second_work = sessions
        .iter()
        .filter(|session| session["role"] == "work")
        .nth(1)
        .unwrap();
    let transcript = world.wf.run(&[
        "session",
        "watch",
        short(second_work["id"].as_str().unwrap()),
        "--no-follow",
        "--full",
    ]);
    assert!(
        transcript.contains("add a test"),
        "the reviewer's note reaches the next session"
    );
}

/// What the coder does in a new conversation, and what it does when it goes on in one whose work
/// came back.
const WORK_THEN_REWORK: &str = "\
sh echo hi >> hello.txt && git add hello.txt && git commit -q -m hello
sh \"$WF_BIN\" comment {item} \"did it\" --resolve-change-requests || true
wf work submit
turn
say I still know what I did.
sh echo test > test.txt && git add test.txt && git commit -q -m test
wf comment {item} \"added one\" --resolve-change-requests
wf work submit
";

const CONTINUE_WITHIN_AN_HOUR: &str = "[continue_within]\nfake-coder = \"1h\"\n";

/// An item whose work by `coder` came back from review.
struct CameBack {
    world: World,
    item: String,
    first: String,
}

impl CameBack {
    /// With the machine config `config`.
    async fn new(config: &str) -> Self {
        let world =
            World::agents(&[("coder", WORK_THEN_REWORK), ("other", WORK_THEN_REWORK)]).await;
        world.machine_config(config);
        let item = world
            .wf
            .add(&["--title", "Add hello", "--review", "manual"]);
        world
            .wf
            .run(&["comment", short(&item), "known from the brief"]);
        let first = start_session(&world, &item);
        world.sessions_ended(&["coder submitted"]).await;
        let came_back = Self { world, item, first };
        // The harness closes after the session ended, and only then its conversation can go on.
        came_back
            .world
            .wait("the conversation to close", |_| {
                came_back.record(&came_back.first)["last_sent_ms"].is_u64()
            })
            .await;
        let wf = &came_back.world.wf;
        let item = short(&came_back.item);
        wf.run(&["comment", item, "add a test", "--request-change"]);
        wf.run(&["comment", item, "nice names"]);
        wf.run(&["review", item, "--request-changes"]);
        came_back
    }

    fn record_path(&self, session: &str) -> PathBuf {
        let (_, workforce) =
            wf_cli::workspace::require_workforce(&self.world.wf.repository).unwrap();
        wf_daemon::DataDir::new(self.world.wf.data.join("workforce"))
            .transcript(&workforce, session.parse().unwrap())
            .with_file_name(format!("{session}.agent-session.json"))
    }

    fn record(&self, session: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.record_path(session)).unwrap()).unwrap()
    }

    /// Runs the next work session, by `agent`, until it submitted.
    async fn rework(&self, agent: &str) -> String {
        let started = self
            .world
            .wf(&["session", "start", short(&self.item), "--agent", agent]);
        self.world
            .sessions_ended(&["coder submitted", &format!("{agent} submitted")])
            .await;
        started["session"].as_str().unwrap().to_string()
    }

    fn whole_transcript(&self, session: &str) -> String {
        self.world
            .wf
            .run(&["session", "watch", short(session), "--no-follow", "--full"])
    }

    fn assert_started_afresh(&self, session: &str) {
        assert_eq!(sent_to_agent(&self.world, session, "session/new"), 1);
        let shown = self.world.wf(&["session", "show", short(session)]);
        assert_eq!(shown["continues"], Value::Null, "{shown}");
        let transcript = self.whole_transcript(session);
        for told in ["You are the agent `", "known from the brief", "add a test"] {
            assert!(transcript.contains(told), "{told} is told: {transcript}");
        }
        assert!(!transcript.contains("continues the conversation"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_came_back_goes_on_in_the_warm_conversation_with_what_is_new() {
    let came_back = CameBack::new(CONTINUE_WITHIN_AN_HOUR).await;
    let second = came_back.rework("coder").await;
    let CameBack { world, first, .. } = &came_back;
    assert_eq!(sent_to_agent(world, &second, "session/new"), 0);
    assert_eq!(sent_to_agent(world, &second, "session/resume"), 1);
    assert_eq!(
        came_back.record(&second)["id"],
        came_back.record(first)["id"],
        "the same conversation"
    );
    let transcript = came_back.whole_transcript(&second);
    let continues = format!("continues the conversation of session {}", short(first));
    for shown in [
        continues.as_str(),
        "The work you submitted on task #",
        "add a test",
        "nice names",
        "I still know what I did.",
    ] {
        assert!(transcript.contains(shown), "{shown} is shown: {transcript}");
    }
    for known in ["You are the agent `", "known from the brief", "did it"] {
        assert!(
            !transcript.contains(known),
            "{known} is known: {transcript}"
        );
    }
    let shown = world.wf(&["session", "show", short(&second)]);
    assert_eq!(shown["continues"], first.as_str(), "{shown}");
    let shown = world.wf.run(&["session", "show", short(&second)]);
    assert!(shown.contains(&continues), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_came_back_starts_afresh_once_the_conversation_is_cold() {
    let came_back = CameBack::new(CONTINUE_WITHIN_AN_HOUR).await;
    // As if the agent had last sent something two hours earlier.
    let mut record = came_back.record(&came_back.first);
    let last_sent = record["last_sent_ms"].as_u64().unwrap();
    record["last_sent_ms"] = (last_sent - 2 * 60 * 60 * 1000).into();
    std::fs::write(came_back.record_path(&came_back.first), record.to_string()).unwrap();
    let second = came_back.rework("coder").await;
    came_back.assert_started_afresh(&second);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_agent_starts_afresh_on_work_that_came_back() {
    let config = format!("{CONTINUE_WITHIN_AN_HOUR}fake-other = \"1h\"\n");
    let came_back = CameBack::new(&config).await;
    let second = came_back.rework("other").await;
    came_back.assert_started_afresh(&second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harness_that_never_continues_starts_afresh_on_work_that_came_back() {
    let came_back = CameBack::new("[continue_within]\nfake-coder = \"never\"\n").await;
    let second = came_back.rework("coder").await;
    came_back.assert_started_afresh(&second);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_warm_conversation_that_cannot_be_opened_is_replaced_by_a_new_one_in_the_same_session() {
    let came_back = CameBack::new(CONTINUE_WITHIN_AN_HOUR).await;
    // The fake agent forgets the conversation with the file it keeps its progress in.
    let conversation = came_back.record(&came_back.first)["id"].clone();
    let script = came_back.world.scripts["fake-coder"].to_str().unwrap();
    std::fs::remove_file(format!("{script}.{}", conversation.as_str().unwrap())).unwrap();
    let second = came_back.rework("coder").await;
    assert_eq!(
        sent_to_agent(&came_back.world, &second, "session/resume"),
        1,
        "it was tried"
    );
    came_back.assert_started_afresh(&second);
    assert_eq!(came_back.world.sessions().len(), 2, "no session was lost");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_principal_approving_at_the_round_limit_resolves_the_change_requests_it_overrules() {
    let coder = "\
sh if [ -f hello.txt ]; then echo again >> hello.txt && git commit -q -am again && \"$WF_BIN\" comment {item} \"done\" --resolve-change-requests; else echo hi > hello.txt && git add hello.txt && git commit -q -m hello; fi
wf work submit
";
    let reviewer = "\
sh \"$WF_BIN\" comment {item} \"not yet\" --request-change && \"$WF_BIN\" review --request-changes
";
    let world = review_world(coder, reviewer).await;
    let policy = world.wf.run(&["policy", "show"]);
    let path = world.wf.root.path().join("bounded-policy.toml");
    std::fs::write(
        &path,
        format!(
            "{policy}\n[[review]]\nname = \"bounded\"\nmax_rounds = 1\n\
             steps = [{{ requires = [\"review\"] }}]\n"
        ),
    )
    .unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "bounded"]);
    world.sessions_ended(&["coder submitted"]).await;
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed"])
        .await;
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed", "coder submitted"])
        .await;
    world
        .wait("the round limit", |world| {
            world.item(&item)["review_status"]["status"] == "round_limit_reached"
        })
        .await;
    let shown = world.item(&item);
    assert_eq!(shown["state"], "review");
    assert_eq!(shown["open"].as_array().unwrap().len(), 1, "{shown}");

    let approved = world.wf.run(&["review", short(&item), "--approve"]);
    assert!(
        approved.contains("resolving the change request it overruled"),
        "{approved}"
    );
    assert_eq!(world.item(&item)["open"], serde_json::json!([]));
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
}

/// A coder and three reviewers, all started by the dispatcher, and a review level `wide` of three
/// steps at once.
async fn wide_review_world(reviewers: [&str; 3]) -> World {
    let world = World::agents(&[
        ("coder", COMMIT_AND_SUBMIT),
        ("alpha", reviewers[0]),
        ("beta", reviewers[1]),
        ("gamma", reviewers[2]),
    ])
    .await;
    world.automate("coder", "work");
    let mut device = vec![
        "device",
        "edit",
        "--max-sessions",
        "4",
        "--agent",
        "coder=1",
    ];
    let hosted = ["alpha=1", "beta=1", "gamma=1"];
    for (name, hosted) in ["alpha", "beta", "gamma"].into_iter().zip(hosted) {
        world.wf.run(&[
            "agent",
            "edit",
            name,
            "--start",
            "auto",
            "--role",
            "review",
            "--capability",
            "review",
        ]);
        device.extend(["--agent", hosted]);
    }
    world.wf.run(&device);
    let policy = world.wf.run(&["policy", "show"]);
    let path = world.wf.root.path().join("wide-policy.toml");
    std::fs::write(
        &path,
        format!(
            "{policy}\n[[review]]\nname = \"wide\"\nsteps = [[\n  \
             {{ name = \"security\", requires = [\"review\"] }},\n  \
             {{ name = \"style\", requires = [\"review\"] }},\n  \
             {{ name = \"general\", requires = [\"review\"] }},\n]]\n"
        ),
    )
    .unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
    world
}

fn live_reviews(world: &World) -> Vec<Value> {
    world
        .sessions()
        .into_iter()
        .filter(|session| session["role"] == "review" && session["status"] == "live")
        .collect()
}

const APPROVE_WHEN_LET: &str = "\
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
wf review --approve
";

#[tokio::test(flavor = "multi_thread")]
async fn steps_that_run_at_once_start_three_sessions_and_merge_after_the_last_approval() {
    let world = wide_review_world([APPROVE_WHEN_LET; 3]).await;
    let item = world.wf.add(&["--title", "Add hello", "--review", "wide"]);
    world
        .wait("three reviews at once", |world| {
            live_reviews(world).len() == 3
        })
        .await;
    let mut agents: Vec<String> = live_reviews(&world)
        .iter()
        .map(|session| session["agent"].as_str().unwrap().to_string())
        .collect();
    agents.sort();
    agents.dedup();
    assert_eq!(agents.len(), 3, "one agent for each step: {agents:?}");
    let shown = world.item(&item);
    assert_eq!(shown["state"], "review");
    assert_eq!(
        shown["review_status"]["open"],
        serde_json::json!(["security", "style", "general"])
    );

    std::fs::write(world.wf.data.join("go"), "").unwrap();
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(world.item(&item)["review_status"]["status"], "merged");
    world.pull();
    assert!(world.wf.repository.join("hello.txt").is_file());
    let reviewed = statuses(&world)
        .into_iter()
        .filter(|status| status.ends_with("reviewed"))
        .count();
    assert_eq!(reviewed, 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_request_from_one_step_sends_the_item_back_while_the_others_finish() {
    let requesting = "\
sh while [ ! -f \"$XDG_DATA_HOME/changes\" ]; do sleep 0.1; done
sh \"$WF_BIN\" comment {item} \"add a test\" --request-change && \"$WF_BIN\" review --request-changes
";
    let world = wide_review_world([requesting, APPROVE_WHEN_LET, APPROVE_WHEN_LET]).await;
    let item = world.wf.add(&["--title", "Add hello", "--review", "wide"]);
    world
        .wait("three reviews at once", |world| {
            live_reviews(world).len() == 3
        })
        .await;
    // The sent-back item would start the coder again.
    world
        .wf
        .run(&["agent", "edit", "coder", "--start", "manual"]);
    std::fs::write(world.wf.data.join("changes"), "").unwrap();
    world
        .wait("the item sent back", |world| {
            world.item(&item)["state"] == "open"
        })
        .await;
    assert_eq!(
        world.item(&item)["review_status"]["status"],
        "changes_requested"
    );
    assert_eq!(live_reviews(&world).len(), 2, "the others go on");

    std::fs::write(world.wf.data.join("go"), "").unwrap();
    world
        .wait("the other reviews finished", |world| {
            live_reviews(world).is_empty()
        })
        .await;
    let shown = world.item(&item);
    assert_eq!(shown["state"], "open", "{shown}");
    assert_eq!(shown["review_status"]["status"], "changes_requested");
    let reviewed = statuses(&world)
        .into_iter()
        .filter(|status| status.ends_with("reviewed"))
        .count();
    assert_eq!(reviewed, 3, "{:?}", statuses(&world));
    assert!(!world.wf.repository.join("hello.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_review_started_by_hand_takes_the_step_asked_for() {
    let world = wide_review_world([APPROVE_WHEN_LET; 3]).await;
    for name in ["alpha", "beta", "gamma"] {
        world.wf.run(&["agent", "edit", name, "--start", "manual"]);
    }
    let item = world.wf.add(&["--title", "Add hello", "--review", "wide"]);
    world
        .wait("the item in review", |world| {
            world.item(&item)["state"] == "review"
        })
        .await;
    let unclear = world
        .wf
        .fail(&["session", "start", short(&item), "-a", "alpha"]);
    assert!(
        unclear.contains("several review steps are open (security, style, general)"),
        "{unclear}"
    );
    let unknown = world.wf.fail(&[
        "session",
        "start",
        short(&item),
        "-a",
        "alpha",
        "--step",
        "perf",
    ]);
    assert!(
        unknown.contains("no open review step is called `perf`"),
        "{unknown}"
    );

    world.wf.run(&[
        "session",
        "start",
        short(&item),
        "-a",
        "alpha",
        "--step",
        "style",
    ]);
    world
        .wait("the review", |world| live_reviews(world).len() == 1)
        .await;
    let held = world.wf.fail(&[
        "session",
        "start",
        short(&item),
        "-a",
        "beta",
        "--step",
        "style",
    ]);
    assert!(
        held.contains("no open review step is called `style`"),
        "{held}"
    );
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    world
        .wait("the review ended", |world| live_reviews(world).is_empty())
        .await;
    assert_eq!(
        world.item(&item)["review_status"]["approved"],
        serde_json::json!(["style"])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn reviews_of_one_step_started_at_once_start_one_session() {
    let world = wide_review_world([APPROVE_WHEN_LET; 3]).await;
    for name in ["alpha", "beta", "gamma"] {
        world.wf.run(&["agent", "edit", name, "--start", "manual"]);
    }
    let item = world.wf.add(&["--title", "Add hello", "--review", "wide"]);
    world
        .wait("the item in review", |world| {
            world.item(&item)["state"] == "review"
        })
        .await;

    // The first start waits inside the lock of the item and role while the others come: they are
    // refused at once, where without the lock they would wait beside it.
    let held = world.daemon().hold_starts().await;
    let (finished, starts) = std::sync::mpsc::channel();
    for agent in ["alpha", "beta", "gamma"] {
        let mut command = world.wf.command(&[
            "session",
            "start",
            short(&item),
            "-a",
            agent,
            "--step",
            "style",
        ]);
        let finished = finished.clone();
        std::thread::spawn(move || finished.send(common::output(&mut command)));
    }
    for _ in 0..2 {
        let refused = starts
            .recv_timeout(WAIT_LIMIT)
            .expect("a start while another holds the lock is refused at once");
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(
            !refused.status.success() && error.contains("already starting"),
            "{refused:?}"
        );
    }
    drop(held);
    let started = starts
        .recv_timeout(WAIT_LIMIT)
        .expect("the first start ends");
    assert!(started.status.success(), "{started:?}");
    assert_eq!(live_reviews(&world).len(), 1, "{:?}", world.sessions());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_critical_item_waits_for_a_person_after_the_agent_approves() {
    let world = review_world(COMMIT_AND_SUBMIT, "wf review --approve\n").await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "critical"]);
    world
        .wait("the principal step", |world| {
            world.item(&item)["review_status"]["steps"] == serde_json::json!(["principal"])
        })
        .await;
    // A merge would be queued as the reviewer's session ends, or by the dispatcher's next pass:
    // a comment after the end wakes a pass that sees both.
    world
        .wait("the sessions to end", |world| {
            world
                .sessions()
                .iter()
                .all(|session| session["status"] != "live")
        })
        .await;
    world
        .dispatched(|world| {
            world
                .wf
                .run(&["comment", short(&item), "waiting for the principal"]);
        })
        .await;
    assert!(world.item(&item)["merging"].is_null());
    assert_eq!(world.item(&item)["state"], "review");
    assert!(!world.wf.repository.join("hello.txt").exists());

    world
        .wf
        .run(&["review", short(&item), "--approve", "--note", "ship it"]);
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    world.pull();
    assert!(world.wf.repository.join("hello.txt").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn approving_with_a_clean_checkout_tells_of_the_review_and_not_of_the_merge() {
    let world = review_world(COMMIT_AND_SUBMIT, "wf review --approve\n").await;
    let told = world.notify_to_file();
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "critical"]);
    world
        .wait("the principal step is told of", |_| {
            !told_of(&told).is_empty()
        })
        .await;
    assert!(
        told_of(&told)[0].starts_with(&format!("principal_review|{}|", short(&item))),
        "{:?}",
        told_of(&told)
    );

    world.wf.run(&["review", short(&item), "--approve"]);
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    // An entry that waited while the merge ran would be told of in a pass before the end of
    // this one.
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "merged"]);
        })
        .await;
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
    let told = told_of(&told);
    assert_eq!(told.len(), 1, "nothing but the review is told of: {told:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn submitted_work_reopened_by_mistake_goes_back_to_review_and_merges() {
    let world = World::new(COMMIT_AND_SUBMIT).await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "manual"]);
    let never = world.wf.add(&["--title", "Not started", "--draft"]);
    start_session(&world, &item);
    world.ended_session().await;
    assert_eq!(world.item(&item)["state"], "review");

    world.wf.run(&["task", "open", short(&item)]);
    assert_eq!(world.item(&item)["state"], "open");
    let back = world.wf.run(&["task", "review", short(&item)]);
    assert!(back.contains("put in review"), "{back}");
    assert_eq!(world.item(&item)["state"], "review");
    world.wf.run(&["review", short(&item), "--approve"]);
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;

    let events = world.wf.json(&["log"]).as_array().unwrap().len();
    let late = ["review", short(&item), "--approve", "--note", "again"];
    let refused = world.wf.fail(&late);
    assert!(
        refused.contains(&format!("#{} is not in review", short(&item))),
        "{refused}"
    );
    assert_eq!(
        world.wf.json(&["log"]).as_array().unwrap().len(),
        events,
        "the note of a refused verdict is not written either"
    );

    let refused = world.wf.fail(&["task", "review", short(&never)]);
    assert!(
        refused.contains(&format!(
            "#{} has no submitted work to review",
            short(&never)
        )),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_escalated_review_goes_to_the_principal() {
    let world = review_world(
        COMMIT_AND_SUBMIT,
        "wf review --escalate --note \"unsure\"\n",
    )
    .await;
    let item = world
        .wf
        .add(&["--title", "Add hello", "--review", "standard"]);
    world.sessions_ended(&["coder submitted"]).await;
    world
        .wait("the principal step", |world| {
            world.item(&item)["review_status"]["steps"] == serde_json::json!(["principal"])
        })
        .await;
    let refused = world
        .wf
        .fail(&["review", short(&item), "--request-changes", "--note", "no"]);
    assert!(
        refused.contains("needs at least one open change request"),
        "{refused}"
    );
    world
        .wf
        .run(&["comment", short(&item), "not like this", "--request-change"]);
    world.wf.run(&["review", short(&item), "--request-changes"]);
    assert_eq!(world.item(&item)["state"], "open");
    let message = world.wf.fail(&["review", short(&item), "--escalate"]);
    assert!(message.contains("only an agent can escalate"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn approved_work_that_conflicts_goes_back_to_open_and_the_next_submission_rebases_it() {
    // The second session finds its commit there already and waits to be let go; its submission
    // is refused for the conflict, the turn ends, and it resolves the file and submits again in
    // the next.
    let coder = "\
sh if [ \"$(git log -1 --format=%s)\" != branch ]; then echo branch > file.txt && git add file.txt && git commit -q -m branch; else while [ ! -f \"$XDG_DATA_HOME/again\" ]; do sleep 0.1; done; fi
wf work submit
turn
sh echo branch > file.txt
wf work submit
";
    let reviewer = "\
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
wf review --approve
";
    let world = review_world(coder, reviewer).await;
    let item = world
        .wf
        .add(&["--title", "Change the file", "--review", "light"]);
    world
        .wait("the submission", |world| {
            world.item(&item)["state"] == "review"
        })
        .await;
    let first = world
        .sessions()
        .into_iter()
        .find(|session| session["role"] == "work")
        .unwrap();
    let approved = first["commit"].as_str().unwrap().to_string();

    // Main moves while the review runs, so the approved work conflicts with it. Moved before the
    // review starts, the work would go back when offered, with a change request, and never merge.
    world
        .wait("the review session", |world| {
            world
                .sessions()
                .iter()
                .any(|session| session["role"] == "review")
        })
        .await;
    let repository = &world.bare();
    world.push_file("file.txt", "main\n", "main moves on");
    let main = git_in(repository, &["rev-parse", "main"]);
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    // The item is open only until the next session starts on it, so the note is waited for.
    world
        .wait("the conflict", |world| {
            comments(&world.item(&item))
                .as_array()
                .unwrap()
                .iter()
                .any(|note| {
                    note["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("conflicts in file.txt"))
                })
        })
        .await;
    assert_ne!(world.item(&item)["state"], "review");
    assert_eq!(git_in(repository, &["rev-parse", "main"]), main);
    let branch = format!("wf/{}", &item[..12]);
    assert_eq!(
        git_in(repository, &["rev-parse", &branch]),
        approved,
        "approved work is never rewritten"
    );
    // The move back to open names the conflict comment as its reason.
    {
        use wf_core::event::EventBody;
        use wf_core::id::CommentId;
        use wf_core::item::TaskState;
        let socket = world.wf.root.path().join("run/workforce/daemon.sock");
        let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
        let token = wf_daemon::DataDir::new(world.wf.data.join("workforce")).read_principal_token();
        let mut client = wf_daemon::client::DaemonClient::connect(&socket, token)
            .unwrap()
            .expect("a daemon");
        let events = client.events(workforce).unwrap();
        let conflict = events
            .iter()
            .position(|event| {
                matches!(&event.content.body, EventBody::Commented(comment)
                    if comment.text.contains("conflicts in file.txt"))
            })
            .expect("the conflict comment");
        let moved = events[conflict..]
            .iter()
            .find_map(|event| {
                let EventBody::TaskMoved(moved) = &event.content.body else {
                    return None;
                };
                (moved.to == TaskState::Open).then_some(moved)
            })
            .expect("the move back to open");
        assert_eq!(moved.because, Some(CommentId::from(events[conflict].id())));
    }

    // The next session's submission rebases the branch and stops at the conflict; the session
    // stays live, is told of the file, resolves it, and its work is reviewed again and merges.
    std::fs::write(world.wf.data.join("again"), "").unwrap();
    world
        .sessions_ended(&["coder submitted", "reviewer reviewed", "coder submitted"])
        .await;
    world
        .wait("the item done", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(
        statuses(&world),
        [
            "coder submitted",
            "reviewer reviewed",
            "coder submitted",
            "reviewer reviewed"
        ]
    );
    let mut sessions = world.sessions();
    sessions.reverse();
    let ended = sessions
        .iter()
        .filter(|session| session["role"] == "work")
        .nth(1)
        .unwrap();
    let second = ended["id"].as_str().unwrap();
    let resubmitted = ended["commit"].as_str().unwrap();
    assert_ne!(resubmitted, approved);
    assert_eq!(
        git_in(repository, &["rev-parse", &format!("{resubmitted}^")]),
        main
    );
    let transcript = world
        .wf
        .run(&["session", "watch", short(second), "--no-follow", "--full"])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        transcript.contains("the rebase stopped at a commit that conflicts in file.txt"),
        "the refusal reaches the agent: {transcript}"
    );
    assert!(
        transcript.contains("the rebase is stopped at a commit that conflicts in file.txt"),
        "the nudge names the file: {transcript}"
    );
    assert_eq!(git_in(repository, &["show", "main:file.txt"]), "branch");
}

fn inbox(world: &World) -> Vec<Value> {
    world.wf(&["inbox"]).as_array().unwrap().clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_permission_request_waits_in_the_inbox_until_the_principal_answers() {
    let script = "\
permission
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Needs permission"]);
    start_session(&world, &item);
    world
        .wait("the request", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "permission")
        })
        .await;
    let entry = inbox(&world)
        .into_iter()
        .find(|entry| entry["kind"] == "permission")
        .unwrap();
    assert!(
        entry["what"].as_str().unwrap().contains("Edit file"),
        "{entry}"
    );
    assert_eq!(world.sessions()[0]["status"], "live");

    let session = entry["session"].as_str().unwrap();
    let said = world.wf.run(&["session", "allow", short(session)]);
    assert!(said.contains("allowed: Edit file"), "{said}");
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted");
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("permission: yes"), "{transcript}");
    // The merge task merges after the session has ended.
    world
        .wait("an empty inbox", |world| inbox(world).is_empty())
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_work_of_an_item_can_be_read_and_checked_out() {
    let script = "\
sh echo four >> file.txt && git commit -q -am four
wf work release --note later
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Adds a line"]);
    start_session(&world, &item);
    world.ended_session().await;

    let stat = world.wf.run(&["task", "diff", short(&item), "--stat"]);
    assert!(stat.contains("file.txt | 1 +"), "{stat}");
    let diff = world
        .wf
        .json(&["task", "diff", short(&item), "--", "file.txt"]);
    assert!(
        diff["committed"].as_str().unwrap().contains("+four"),
        "{diff}"
    );
    // An option's separate value is not taken for a path.
    let wide = world.wf.json(&[
        "task",
        "diff",
        short(&item),
        "--diff-algorithm",
        "patience",
        "--",
        "file.txt",
    ]);
    assert!(
        wide["committed"].as_str().unwrap().contains("+four"),
        "{wide}"
    );

    let path = world.wf.run(&["task", "path", short(&item)]);
    assert!(
        std::path::Path::new(path.trim()).join("file.txt").is_file(),
        "{path}"
    );

    let checkout = world.wf.json(&["task", "checkout", short(&item)]);
    let head = git_in(&world.wf.repository, &["rev-parse", "HEAD"]);
    assert_eq!(checkout["commit"], head);
    assert!(
        std::fs::read_to_string(world.wf.repository.join("file.txt"))
            .unwrap()
            .contains("four")
    );
    world.wf.run(&["task", "checkout", "-"]);
    assert_eq!(
        git_in(&world.wf.repository, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_diff_says_when_the_agent_has_not_made_any_commits() {
    let world = World::importing_often("hang\n").await;
    let item = world.wf.add(&["--title", "Still thinking"]);
    start_agent(&world, &item).await;

    let text = world.wf.run(&["task", "diff", short(&item)]);
    assert!(text == "the agent has not made any commits\n", "{text}");
    let diff = world.wf.json(&["task", "diff", short(&item)]);
    assert!(diff["committed"].is_null(), "{diff}");

    // Commits that change nothing are an empty diff.
    let path = world.wf.run(&["task", "path", short(&item)]);
    let repository = Path::new(path.trim());
    // The agent has its name from its environment, which the test commits without.
    set_identity(repository);
    git_in(
        repository,
        &["commit", "-q", "--allow-empty", "-m", "nothing"],
    );
    world
        .wait("the commit to be copied", |world| {
            world.wf.json(&["task", "diff", short(&item)])["committed"] == ""
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_diff_of_a_working_item_follows_the_commits_the_daemon_copies_and_has_no_uncommitted_part()
 {
    let world = World::importing_often("hang\n").await;
    let item = world.wf.add(&["--title", "Working"]);
    start_agent(&world, &item).await;
    let path = world.wf.run(&["task", "path", short(&item)]);
    let repository = Path::new(path.trim());

    // Edits and a new file are not shown: the session took no snapshot of them, and wf runs no
    // git with the agent repository's own `.git`.
    std::fs::write(repository.join("new.txt"), "brand new\n").unwrap();
    let mut text = std::fs::read_to_string(repository.join("file.txt")).unwrap();
    text.push_str("edited\n");
    std::fs::write(repository.join("file.txt"), text).unwrap();
    let diff = world.wf.json(&["task", "diff", short(&item)]);
    assert!(diff["committed"].is_null(), "{diff}");
    assert!(diff.get("uncommitted").is_none(), "{diff}");

    // A commit is copied into the principal's repository within a few seconds.
    // The agent has its name from its environment, which the test commits without.
    set_identity(repository);
    git_in(repository, &["add", "--all"]);
    git_in(repository, &["commit", "-q", "-m", "edit"]);
    world
        .wait("the commit to be copied", |world| {
            world.wf.json(&["task", "diff", short(&item)])["committed"]
                .as_str()
                .is_some_and(|committed| {
                    committed.contains("+edited") && committed.contains("+brand new")
                })
        })
        .await;

    // Once the session has ended, only the commits are shown.
    std::fs::write(repository.join("later.txt"), "later\n").unwrap();
    world.wf.run(&[
        "session",
        "stop",
        short(world.sessions()[0]["id"].as_str().unwrap()),
    ]);
    world.ended_session().await;
    let diff = world.wf.json(&["task", "diff", short(&item)]);
    assert!(diff["committed"].as_str().unwrap().contains("+edited"));
    assert!(diff.get("uncommitted").is_none(), "{diff}");
}

/// The id of the first comment in the log that says `text`.
fn comment_id(world: &World, text: &str) -> Option<String> {
    logged_events(world).iter().find_map(|event| {
        let EventBody::Commented(comment) = &event.content.body else {
            return None;
        };
        (comment.text == text)
            .then(|| wf_core::id::HashId::to_base32(&wf_core::id::CommentId::from(event.id())))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_the_agent_takes_in_after_its_turn_shows_the_work_the_session_parked_on() {
    let script = "\
hold
sh echo asked > notes.md
wf comment {item} \"which crate?\" --block
await-prompt
turn
sh echo answered > notes.md
wf comment {item} \"went on\"
hang
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Drafts notes"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    world
        .wait("the work after the answer", |world| {
            world.wf.json(&["task", "diff", short(&item)])["uncommitted"]
                .as_str()
                .is_some_and(|uncommitted| uncommitted.contains("+answered"))
        })
        .await;
    let answer = comment_id(&world, "Use humantime").unwrap();
    let diff = world
        .wf
        .json(&["task", "diff", "--at", short(&answer), short(&item)]);
    let uncommitted = diff["uncommitted"].as_str().unwrap();
    assert!(uncommitted.contains("+asked"), "{diff}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_diff_of_a_working_item_has_its_latest_snapshot_and_a_comment_shows_the_work_at_it() {
    let script = "\
sh echo one > notes.md && \"$WF_BIN\" comment {item} \"drafting\"
sh echo two > notes.md
wf comment {item} \"which crate?\" --block
turn
sh echo three > notes.md
wf comment {item} \"went on\"
hang
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Drafts notes"]);
    start_session(&world, &item);
    world
        .wait("the session to park", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    world.wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    let comment = |text: &str| comment_id(&world, text);
    // The snapshot at a comment is recorded once the comment is in the log.
    world
        .wait("the snapshot at the comment after the park", |world| {
            let diff = world.wf.json(&["task", "diff", short(&item)]);
            diff["uncommitted"]
                .as_str()
                .is_some_and(|uncommitted| uncommitted.contains("+three"))
        })
        .await;
    let diff = world.wf.json(&["task", "diff", short(&item)]);
    assert!(diff["committed"].is_null(), "{diff}");
    let text = world.wf.run(&["task", "diff", short(&item)]);
    assert!(
        text.starts_with("the agent has not made any commits\n\nuncommitted, against "),
        "{text}"
    );

    // The work at the session's comment, and at the blocker the principal's answer resolves.
    let at = |text: &str| {
        let comment = comment(text).unwrap();
        world
            .wf
            .json(&["task", "diff", "--at", &comment[..8], short(&item)])
    };
    for (text, written) in [
        ("drafting", "+one"),
        ("which crate?", "+two"),
        ("Use humantime", "+two"),
        ("went on", "+three"),
    ] {
        let diff = at(text);
        assert_eq!(diff["committed"], "", "{text}: {diff}");
        let uncommitted = diff["uncommitted"].as_str().unwrap();
        assert!(uncommitted.contains(written), "{text}: {diff}");
    }
    let text = world.wf.run(&[
        "task",
        "diff",
        "--at",
        &comment("drafting").unwrap()[..8],
        short(&item),
    ]);
    assert!(text.contains("\nuncommitted, against "), "{text}");
    assert!(text.contains("+one"), "{text}");
    world.wf.run(&["comment", short(&item), "a remark"]);
    let error = world.wf.fail(&[
        "task",
        "diff",
        "--at",
        &comment("a remark").unwrap()[..8],
        short(&item),
    ]);
    assert!(error.contains("shows no work"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_options_given_to_git_apply_to_the_uncommitted_part_too() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
sh mkdir src && echo kept > src/kept.txt && echo other > other.txt
wf comment {item} \"drafting\"
hang
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Drafts in src"]);
    start_agent(&world, &item).await;
    world
        .wait("the snapshot at the comment", |world| {
            world.wf.json(&["task", "diff", short(&item)])["uncommitted"]
                .as_str()
                .is_some_and(|uncommitted| uncommitted.contains("+kept"))
        })
        .await;

    let diff = world.wf.json(&["task", "diff", short(&item), "--stat"]);
    let uncommitted = diff["uncommitted"].as_str().unwrap();
    assert!(uncommitted.contains("src/kept.txt | "), "{diff}");
    assert!(!uncommitted.contains("+kept"), "{diff}");
    let diff = world.wf.json(&["task", "diff", short(&item), "--", "src/"]);
    let uncommitted = diff["uncommitted"].as_str().unwrap();
    assert!(uncommitted.contains("+kept"), "{diff}");
    assert!(!uncommitted.contains("other.txt"), "{diff}");
    assert!(diff["committed"] == "", "{diff}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_comment_shows_the_work_at_it_also_once_the_item_is_merged() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf comment {item} \"wrote hello\"
sh echo bye > bye.txt && git add bye.txt && git commit -q -m \"add bye\"
wf comment {item} \"wrote bye\"
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add hello and bye"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let comment = |text: &str| {
        logged_events(&world)
            .iter()
            .find_map(|event| {
                let EventBody::Commented(comment) = &event.content.body else {
                    return None;
                };
                (comment.text == text).then(|| {
                    wf_core::id::HashId::to_base32(&wf_core::id::CommentId::from(event.id()))
                })
            })
            .unwrap()
    };
    let at = |text: &str| {
        let comment = comment(text);
        world
            .wf
            .json(&["task", "diff", "--at", &comment[..8], short(&item)])
    };

    let diff = at("wrote hello");
    let committed = diff["committed"].as_str().unwrap();
    assert!(committed.contains("+hi"), "{diff}");
    assert!(!committed.contains("+bye"), "{diff}");
    let diff = at("wrote bye");
    let committed = diff["committed"].as_str().unwrap();
    assert!(
        committed.contains("+hi") && committed.contains("+bye"),
        "{diff}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_work_of_a_merged_item_is_what_its_merge_brought_in() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let merge = git_in(&world.bare(), &["rev-parse", "main"]);
    world.pull();
    world.push_file("later.txt", "later\n", "later");

    let diff = world.wf.json(&["task", "diff", short(&item)]);
    assert_eq!(diff["commit"], session["commit"], "{diff}");
    assert_eq!(diff["merge"], merge.as_str(), "{diff}");
    let text = diff["committed"].as_str().unwrap();
    assert!(text.contains("+hi"), "{diff}");
    assert!(!text.contains("later"), "{diff}");

    let checkout = world.wf.json(&["task", "checkout", short(&item)]);
    assert_eq!(checkout["commit"], session["commit"]);
    world.wf.run(&["task", "checkout", "-"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn log_follow_prints_events_as_they_arrive() {
    let world =
        World::new("say hello\nwf comment {item} \"halfway there\"\nwf work release --note done\n")
            .await;
    let item = world.wf.add(&["--title", "Watched"]);
    world.wf.add(&["--title", "Not followed"]);
    let mut follow = common::KillOnDrop(
        world
            .wf
            .command(&["log", "--follow", &item, "--json"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = follow.stdout.take().unwrap();
    let (lines, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(stdout)) {
            let Ok(line) = line else { return };
            if lines.send(line).is_err() {
                return;
            }
        }
    });
    // The log of the item starts with its creation.
    loop {
        let line = received.recv_timeout(Duration::from_secs(10)).unwrap();
        if line.contains("\"created\"") {
            break;
        }
    }

    start_session(&world, &item);
    world.ended_session().await;
    let mut kinds = Vec::new();
    while let Ok(line) = received.recv_timeout(Duration::from_secs(5)) {
        let line: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(line["data"]["title"], "Watched", "{line}");
        kinds.push(line["data"]["kind"].as_str().unwrap().to_string());
        if kinds.last().map(String::as_str) == Some("session_ended") {
            break;
        }
    }
    drop(follow);
    assert!(kinds.contains(&"session_started".to_string()), "{kinds:?}");
    assert!(kinds.contains(&"comment".to_string()), "{kinds:?}");
    assert_eq!(
        kinds.last().map(String::as_str),
        Some("session_ended"),
        "{kinds:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn running_wf_is_allowed_without_asking_anyone() {
    let script = "\
permission wf task show {item} 2>&1 | head -40
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Reads itself"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted");
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("allowed by rules"), "{transcript}");
    assert!(transcript.contains("permission: yes"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_writes_what_it_noticed_beside_its_item_as_a_draft_task() {
    let script = "\
permission wf task add --draft --title \"The network tests need a run outside the sandbox\" --body \"Seen in #{item}\"
wf task add --draft --title \"The network tests need a run outside the sandbox\" --body \"Seen in #{item}\"
wf work submit
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Touches the network"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("allowed by rules"), "{transcript}");

    let drafts = world.wf(&["task", "list", "--state", "draft"]);
    let drafts = drafts.as_array().unwrap();
    assert_eq!(drafts.len(), 1, "{drafts:?}");
    let draft = world.item(drafts[0]["id"].as_str().unwrap());
    assert_eq!(
        draft["title"], "The network tests need a run outside the sandbox",
        "{draft}"
    );
    assert_eq!(draft["author"]["kind"], "agent", "{draft}");

    // It waits for the principal to read it, until they act on it.
    let drafts_waiting = |world: &World| {
        inbox(world)
            .into_iter()
            .filter(|entry| entry["kind"] == "draft")
            .collect::<Vec<_>>()
    };
    let waiting = drafts_waiting(&world);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0]["item"], draft["id"], "{waiting:?}");
    assert!(
        waiting[0]["what"]
            .as_str()
            .unwrap()
            .starts_with("drafted by @"),
        "{waiting:?}"
    );
    world
        .wf
        .run(&["task", "open", draft["id"].as_str().unwrap()]);
    assert_eq!(drafts_waiting(&world), Vec::<Value>::new());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_principal_marks_a_draft_read_and_it_stays_a_draft() {
    let script = "\
wf task add --draft --title \"A flaky test\" --body \"Seen once.\"
wf task add --draft --title \"A wrong doc\" --body \"It names the old flag.\"
wf comment {item} \"@ada wrote two drafts\"
wf comment {item} \"which crate?\" --block
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Parse durations"]);
    start_session(&world, &item);
    let waiting = |world: &World, kind: &str| {
        inbox(world)
            .iter()
            .filter(|entry| entry["kind"] == kind)
            .map(|entry| entry["item"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    world
        .wait("the drafts, the mention and the blocker", |world| {
            waiting(world, "draft").len() == 2
                && waiting(world, "mention").len() == 1
                && waiting(world, "blocker").len() == 1
        })
        .await;
    let drafts = waiting(&world, "draft");
    let (first, second) = (short(&drafts[0]), short(&drafts[1]));
    let nothing_waits = world.wf.add(&["--title", "Nothing waits here"]);
    assert_eq!(world.wf.json(&["status"])["waiting_on_you"], 3);
    world.wf.run(&["task", "show", first]);
    assert_eq!(
        waiting(&world, "draft").len(),
        2,
        "showing a draft does not mark it read"
    );

    let error = world
        .wf
        .fail(&["inbox", "read", first, short(&nothing_waits)]);
    assert!(error.contains("no draft and no mention waits"), "{error}");
    assert_eq!(
        waiting(&world, "draft").len(),
        2,
        "nothing is marked when one of the items has nothing to mark"
    );

    let marked = world
        .wf
        .json(&["inbox", "read", first, first, short(&item)]);
    assert_eq!(marked["items"].as_array().unwrap().len(), 2, "{marked}");
    assert_eq!(marked["events"].as_array().unwrap().len(), 2, "{marked}");
    assert_eq!(waiting(&world, "draft"), [drafts[1].clone()]);
    assert_eq!(waiting(&world, "mention"), Vec::<String>::new());
    assert_eq!(world.wf.json(&["status"])["waiting_on_you"], 2);
    let error = world.wf.fail(&["inbox", "read", first]);
    assert!(error.contains("no draft and no mention waits"), "{error}");

    let printed = world.wf.run(&["inbox", "read", second]);
    assert!(printed.contains("marked the draft #"), "{printed}");
    assert_eq!(waiting(&world, "draft"), Vec::<String>::new());
    let held = world.wf(&["task", "list", "--state", "draft"]);
    assert_eq!(held.as_array().unwrap().len(), 2, "still drafts: {held}");
    let log = world.wf.run(&["log", first]);
    assert!(log.contains("draft read"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_bundle_of_an_agent_waits_and_is_told_of_with_the_drafts_in_it_after_it() {
    let script = "\
wf bundle add --draft --title Offline
sh \"$WF_BIN\" task add --draft --title Cache --bundle $(\"$WF_BIN\" bundle list --json | grep -o '\"id\": *\"[a-z0-9]*' | head -1 | cut -d'\"' -f4)
wf work submit
";
    let world = World::new(script).await;
    let told = world.notify_to_file();
    let item = world.wf.add(&["--title", "Plan the offline mode"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");

    let bundles = world.wf(&["bundle", "list"]);
    let bundle = bundles[0]["id"].as_str().unwrap().to_string();
    let tasks = world.wf(&["task", "list", "--state", "draft"]);
    let task = tasks[0]["id"].as_str().unwrap().to_string();
    assert_eq!(tasks[0]["bundle"]["id"], bundle.as_str(), "{tasks}");
    let drafts = |world: &World| {
        inbox(world)
            .iter()
            .filter(|entry| entry["kind"] == "draft")
            .map(|entry| entry["item"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let is_told_of = |id: &str| {
        let lines = std::fs::read_to_string(&told).unwrap_or_default();
        lines
            .lines()
            .any(|line| line.starts_with("draft|") && line.contains(short(id)))
    };
    assert_eq!(drafts(&world), [bundle.as_str()]);
    world
        .wait("the notification of the bundle", |_| is_told_of(&bundle))
        .await;

    assert!(!is_told_of(&task), "the bundle stands for its draft task");

    let printed = world.wf.run(&["inbox", "read", short(&bundle)]);
    assert!(printed.contains("marked the draft #"), "{printed}");
    assert_eq!(drafts(&world), Vec::<String>::new());
    assert_eq!(world.wf(&["bundle", "list"])[0]["state"], "draft");

    world.wf.run(&["bundle", "open", short(&bundle)]);
    assert_eq!(drafts(&world), [task.as_str()]);
    world
        .wait("the notification of the task", |_| is_told_of(&task))
        .await;
}

/// An operation of an agent that asks for `host` as the nono of its session would, and
/// keeps the answer in `<to>` outside its repository.
fn asks_for_domain(host: &str, to: &std::path::Path) -> String {
    format!(
        "sh curl -sS --http1.1 -H 'X-Nono-Timeout-Secs: 3' --data \
         '{{\"request\":{{\"capability_type\":\"network\",\"host\":\"{host}\",\"port\":443}}}}' \
         --unix-socket \"$(sed -n 's|.*\"unix://\\(.*\\)\".*|\\1|p' \"$FAKE_NONO_PROFILE\")\" \
         http://localhost/ > \"{}\"\n",
        to.display()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_domain_nobody_decides_on_waits_in_the_inbox_and_the_agent_is_told_the_answer() {
    let answers = tempfile::tempdir().unwrap();
    let answer = |name: &str| answers.path().join(name);
    let read = |name: &str| std::fs::read_to_string(answer(name)).unwrap_or_default();
    let script = format!(
        "{}{}{}await-prompt\n{}wf work release --note done\n",
        asks_for_domain("tracker.example", &answer("tracker")),
        asks_for_domain("docs.rs", &answer("first")),
        asks_for_domain("docs.rs", &answer("second")),
        asks_for_domain("docs.rs", &answer("third")),
    );
    let world = World::new(&script).await;
    // An agent that is allowed everything its sandbox allows, as is the default.
    world.in_nono(
        "",
        r#"
[[permissions.decider]]
kind = "hook"
command = ["sh", "-c", "grep -q '\"domain\":{\"host\":\"tracker.example\"' && echo '{\"permission\":\"deny\",\"reason\":\"no trackers\"}'"]
"#,
    );
    let item = world.wf.add(&["--title", "Reads docs"]);
    start_session(&world, &item);
    world
        .wait("the refused tries", |_| !read("second").is_empty())
        .await;
    assert!(
        read("tracker").contains("denied_session"),
        "{}",
        read("tracker")
    );
    assert!(
        read("tracker").contains("no trackers"),
        "{}",
        read("tracker")
    );
    for refused in ["first", "second"] {
        assert!(read(refused).contains("\"denied\""), "{}", read(refused));
    }

    let waiting: Vec<Value> = inbox(&world)
        .into_iter()
        .filter(|entry| entry["kind"] == "permission")
        .collect();
    assert_eq!(waiting.len(), 1, "asked about once: {waiting:?}");
    let what = waiting[0]["what"].as_str().unwrap();
    assert!(
        what.contains("coder asks to connect to docs.rs:443"),
        "{what}"
    );
    let session = waiting[0]["session"].as_str().unwrap().to_string();
    let said = world.wf.run(&["session", "allow", short(&session)]);
    assert!(said.contains("allowed: connect to docs.rs:443"), "{said}");

    // Told during its turn, it tries again in the same session.
    world.ended_session().await;
    assert!(
        read("third").contains("granted_session"),
        "{}",
        read("third")
    );
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow", "--full"]);
    for said in [
        "connections to tracker.example:443 denied by hook sh: no trackers",
        "connection to docs.rs:443 refused: nobody decided on it yet",
        "connections to docs.rs:443 allowed by you",
        "`docs.rs:443` is allowed now",
    ] {
        assert!(transcript.contains(said), "{said}: {transcript}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_is_denied_everything_has_no_socket_to_ask_for_domains() {
    let world = World::new("wf work release --note done\n").await;
    let seen = world.wf.root.path().join("profile.json");
    let keep = format!(
        "case \"$*\" in *fake-acp-agent*) cp \"$profile\" \"{}\" ;; esac\n",
        seen.display()
    );
    world.in_nono(&keep, "");
    let backend = || -> Value {
        let text = std::fs::read_to_string(&seen).unwrap();
        let profile: Value = serde_json::from_str(&text).unwrap();
        profile["network"]["approval_backends"].clone()
    };
    start_session(&world, &world.wf.add(&["--title", "One"]));
    world.ended_session().await;
    assert!(backend()["wf"]["url"].is_string());

    world
        .wf
        .run(&["agent", "edit", "coder", "--permissions", "deny"]);
    start_session(&world, &world.wf.add(&["--title", "Two"]));
    world
        .wait("the second session", |world| {
            let sessions = world.sessions();
            sessions.len() == 2 && sessions.iter().all(|session| session["status"] != "live")
        })
        .await;
    assert_eq!(backend(), Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn nono_is_tried_out_again_once_a_profile_changed_and_no_agent_starts_with_a_broken_one() {
    let world = World::new("wf work release --note done\n").await;
    let tried = world.wf.root.path().join("tried.txt");
    let count = format!(
        "case \"$*\" in *probe-inside*) echo tried >> \"{}\" ;; esac\n",
        tried.display()
    );
    world.in_nono(&count, "");
    let runs_a_session = async |number: usize| {
        start_session(
            &world,
            &world.wf.add(&["--title", &format!("Task {number}")]),
        );
        world
            .wait("the session", |world| {
                let sessions = world.sessions();
                sessions.len() == number
                    && sessions.iter().all(|session| session["status"] != "live")
            })
            .await;
        std::fs::read_to_string(&tried).unwrap().lines().count()
    };
    let first = runs_a_session(1).await;
    assert_eq!(runs_a_session(2).await, first, "nothing changed");
    // It was not there before.
    world.nono_profile("default", r#"{"extends": "base"}"#);
    world.nono_profile("base", r#"{"network": {"allow_domain": ["docs.rs"]}}"#);
    let second = runs_a_session(3).await;
    assert!(second > first);
    world.nono_profile("base", r#"{"network": {"allow_domain": ["*"]}}"#);
    let third = runs_a_session(4).await;
    assert!(third > second);

    world.nono_profile("base", "{\n  \"filesystem\": {\"allow\": [\"~/data\"]}\n}");
    let item = world.wf.add(&["--title", "Not started"]);
    let refused = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "coder"]);
    for said in ["base.json", "filesystem.allow", "~/data"] {
        assert!(refused.contains(said), "{said}: {refused}");
    }
}

/// A stand-in for nono that starts an agent only with the login `the-key` in a file, which it
/// removes, and not in the environment. It adds a line to `log` for each.
fn takes_the_login(log: &std::path::Path) -> String {
    format!(
        "case \"$*\" in *fake-acp-agent*)
  file=$(sed -n 's|.*\"credential_key\": \"file://\\(.*\\)\".*|\\1|p' \"$profile\")
  [ \"$(cat \"$file\")\" = the-key ] || exit 1
  rm \"$file\"
  echo \"started with ${{OPENAI_API_KEY-none}}\" >> \"{}\" ;;
esac
",
        log.display()
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn each_start_of_an_agent_gives_nono_the_login_and_leaves_it_nowhere() {
    let came_back = CameBack::new(CONTINUE_WITHIN_AN_HOUR).await;
    let world = &came_back.world;
    let log = world.wf.root.path().join("started.txt");
    world.in_nono(
        &takes_the_login(&log),
        &format!(
            "[environment]\nset = {{ OPENAI_API_KEY = \"the-key\" }}\n{CONTINUE_WITHIN_AN_HOUR}"
        ),
    );
    // The conversation cannot be opened again, so the harness is started for it, and once more for
    // a new one.
    let conversation = came_back.record(&came_back.first)["id"].clone();
    let script = world.scripts["fake-coder"].to_str().unwrap();
    std::fs::remove_file(format!("{script}.{}", conversation.as_str().unwrap())).unwrap();
    let second = came_back.rework("coder").await;
    came_back.assert_started_afresh(&second);
    assert_eq!(
        std::fs::read_to_string(&log).unwrap(),
        "started with none\n".repeat(2)
    );
    let logins = world.wf.root.path().join(".local/state/wf-logins");
    assert_eq!(std::fs::read_dir(logins).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_of_the_machine_config_decides_before_the_principal_is_asked() {
    let script = "\
permission
say done
wf work release --note done
";
    let world = World::new(script).await;
    world.machine_config(
        r#"
[[permissions.decider]]
kind = "rules"

[[permissions.decider]]
kind = "hook"
command = ["sh", "-c", "grep -q '\"title\":\"Edit file\"' && echo '{\"permission\":\"deny\",\"reason\":\"no edits today\"}'"]
"#,
    );
    let item = world.wf.add(&["--title", "Wants to edit"]);
    start_session(&world, &item);
    world.ended_session().await;
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(
        transcript.contains("denied by hook sh: no edits today"),
        "{transcript}"
    );
    assert!(transcript.contains("permission: no"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_of_the_workforce_can_decide() {
    let world = World::agents(&[
        (
            "coder",
            "permission\nsay done\nwf work release --note done\n",
        ),
        (
            "judge",
            "say Editing files is what the item is for.\n\
             say {\"permission\": \"allow\", \"reason\": \"edits serve the item\"}\n",
        ),
    ])
    .await;
    world.machine_config("[[permissions.decider]]\nkind = \"agent\"\nagent = \"judge\"\n");
    let item = world.wf.add(&["--title", "Wants to edit"]);
    start_session(&world, &item);
    world.ended_session().await;
    let transcript = world
        .wf
        .run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(
        transcript.contains("allowed by agent judge")
            && transcript.contains("edits serve the item"),
        "{transcript}"
    );
    assert!(transcript.contains("permission: yes"), "{transcript}");
    let sessions = world.sessions();
    assert_eq!(sessions.len(), 1, "a judge is no wf session: {sessions:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_every_decider_passes_on_says_why_in_the_inbox() {
    let world = World::new("permission\nsay done\nhang\n").await;
    world.machine_config(
        "[[permissions.decider]]\nkind = \"hook\"\ncommand = [\"sh\", \"-c\", \"echo '{\\\"permission\\\":\\\"ask\\\",\\\"reason\\\":\\\"not sure\\\"}'\"]\n",
    );
    let item = world.wf.add(&["--title", "Unsure"]);
    start_session(&world, &item);
    world
        .wait("the request", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "permission")
        })
        .await;
    let entry = inbox(&world)
        .into_iter()
        .find(|entry| entry["kind"] == "permission")
        .unwrap();
    assert_eq!(entry["passed"], serde_json::json!(["hook sh: not sure"]));
    world
        .wf
        .run(&["session", "deny", short(entry["session"].as_str().unwrap())]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_denied_permission_is_told_no_and_stopping_a_session_drops_its_requests() {
    let world = World::new("permission\nsay done\nhang\n").await;
    let item = world.wf.add(&["--title", "Needs permission"]);
    start_session(&world, &item);
    world
        .wait("the request", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "permission")
        })
        .await;
    let id = world.sessions()[0]["id"].as_str().unwrap().to_string();
    world.wf.run(&["session", "deny", short(&id)]);
    let message = world.wf.fail(&["session", "deny", short(&id)]);
    assert!(message.contains("not waiting for an answer"), "{message}");
    world.wf.run(&["session", "stop", short(&id)]);
    world.ended_session().await;
    // What the agent says to the answer may be recorded after the end, until its harness closes.
    world
        .wait("the agent to be told no", |world| {
            world.transcript(&item).contains("permission: no")
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_session_cancels_its_turn_answers_its_permission_and_reopens_the_item() {
    let world = World::new("permission\nsay never\n").await;
    let item = world.wf.add(&["--title", "Needs permission"]);
    start_session(&world, &item);
    world
        .wait("the request", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "permission")
        })
        .await;
    let id = world.sessions()[0]["id"].as_str().unwrap().to_string();
    world.wf.run(&["session", "stop", short(&id)]);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "cancelled");
    assert_eq!(world.item(&item)["state"], "open");
    // The stop cancels the turn, and with it the request, once the end is written.
    world
        .wait("the request answered cancelled and gone", |world| {
            world.transcript(&item).contains("permission: cancelled")
                && !inbox(world)
                    .iter()
                    .any(|entry| entry["kind"] == "permission")
        })
        .await;
    let transcript = world.transcript(&item);
    assert!(!transcript.contains("never"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_inbox_lists_what_waits_on_the_principal() {
    let world = World::new("").await;
    assert!(inbox(&world).is_empty());
    let item = world.wf.add(&["--title", "Pick a database"]);
    world
        .wf
        .run(&["comment", short(&item), "Which database?", "--block"]);
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["kind"], "blocker");
    assert_eq!(entries[0]["title"], "Pick a database");
    let text = world.wf.run(&["inbox"]);
    assert!(
        text.contains("Pick a database") && text.contains("--resolve"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_belongs_to_its_workforce_whatever_its_committed_workforce_file_says() {
    let world = World::new(COMMIT_AND_SUBMIT).await;
    let repository = &world.wf.repository;
    let file = repository.join(".workforce.toml");
    let right = std::fs::read_to_string(&file).unwrap();
    // The file was committed when an older workforce was here; the working copy is the new one.
    std::fs::write(&file, format!("id = \"{}\"\n", "a".repeat(52))).unwrap();
    git_in(
        repository,
        &["commit", "--quiet", "-am", "an older workforce"],
    );
    std::fs::write(&file, right).unwrap();
    world.push();

    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_reads_its_brief_with_its_instructions_again_with_wf_work_brief() {
    let script = "\
sh \"$WF_BIN\" work brief > brief.md && git add brief.md && git commit -q -m brief
wf work submit
";
    let world = World::new(script).await;
    world.wf.run(&[
        "agent",
        "edit",
        "coder",
        "--instructions",
        "Prefer the standard library.",
    ]);
    let item = world
        .wf
        .add(&["--title", "Add hello", "--body", "- [ ] write the file"]);
    start_session(&world, &item);
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    // The merge task merges after the session has ended.
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let brief = git_in(&world.bare(), &["show", "main:brief.md"]);
    assert!(
        brief.contains("## Instructions\n\nPrefer the standard library.\n"),
        "{brief}"
    );
    assert!(
        brief.starts_with(&format!(
            "You are the agent `coder`, working on task #{}: Add hello\n",
            short(&item)
        )),
        "{brief}"
    );
    assert!(brief.contains("- [ ] 1. write the file"), "{brief}");
    assert!(brief.contains("`wf work submit --note"), "{brief}");

    let outside = world.wf.fail(&["work", "brief"]);
    assert!(outside.contains("WF_SESSION"), "{outside}");
}

/// The first command in backticks in `brief` that starts with `start`.
fn command_in<'brief>(brief: &'brief str, start: &str) -> &'brief str {
    brief
        .split('`')
        .skip(1)
        .step_by(2)
        .find(|span| span.starts_with(start))
        .unwrap_or_else(|| panic!("no `{start}` in {brief}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn the_commands_of_the_brief_lead_to_the_reports_behind_work_that_landed_with_a_merge() {
    the_commands_of_the_brief_lead_to_the_reports("merge", "").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_commands_of_the_brief_lead_to_the_reports_behind_work_that_landed_as_commits() {
    the_commands_of_the_brief_lead_to_the_reports("commits", "").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_commands_of_the_brief_lead_to_the_reports_behind_work_that_landed_squashed() {
    the_commands_of_the_brief_lead_to_the_reports("squash", " --message \"write files\"").await;
}

/// An agent finds why a line is there, and why one that is gone was, with the commands its brief
/// names, when work lands as `landing` says and is submitted with `message`. The history names no
/// tasks, so only the log can tell.
async fn the_commands_of_the_brief_lead_to_the_reports(landing: &str, message: &str) {
    // The first session merges two files, a commit each, and says why they are as they are; its
    // task is archived. The second removes one of them and keeps its brief, and the third runs the
    // commands that brief names, as the test filled them in.
    let coder = "\
sh if [ ! -f hello.txt ]; then echo hi > hello.txt && git add hello.txt && git commit -q -m hello && echo bye > bye.txt && git add bye.txt && git commit -q -m bye && \"$WF_BIN\" comment {item} \"hi, as hello is too long\"; elif [ -f bye.txt ]; then \"$WF_BIN\" work brief > \"$XDG_DATA_HOME/brief\" && git rm -q bye.txt && git commit -q -m 'no farewell'; else sh -e \"$XDG_DATA_HOME/look-up\" > \"$XDG_DATA_HOME/found\" 2>&1; fi
sh if [ -f \"$XDG_DATA_HOME/look-up\" ]; then \"$WF_BIN\" work submit; else \"$WF_BIN\" work submit --note \"greets in one word\"MESSAGE; fi
"
    .replace("MESSAGE", message);
    let world = World::new(&coder).await;
    let merge = format!("landing = \"{landing}\"\ntask_reference = \"omitted\"\n");
    history_policy(&world, &merge, "agent");
    for (title, ended) in [
        ("Add a greeting", &["coder submitted"][..]),
        ("Drop the farewell", &["coder submitted"; 2]),
    ] {
        let item = world.wf.add(&["--title", title]);
        start_session(&world, &item);
        world.sessions_ended(ended).await;
        world
            .wait("the merge", |world| world.item(&item)["state"] == "done")
            .await;
        if title == "Add a greeting" {
            world.wf.run(&["task", "archive", short(&item)]);
        }
    }
    let data = &world.wf.data;
    let brief = std::fs::read_to_string(data.join("brief")).unwrap();

    let blame = command_in(&brief, "wf blame").replace("<file>:<line>", "hello.txt:1");
    let log = command_in(&brief, "git log -- <file>").replace("<file>", "bye.txt");
    let blame_commit = command_in(&brief, "wf blame <commit>").replace("<commit>", "\"$commit\"");
    let show = command_in(&brief, "wf task show").replace("<task>", "\"$task\"");
    let search = command_in(&brief, "wf task search").replace("<words>", "too long");
    let script = format!(
        "wf() {{ \"$WF_BIN\" \"$@\"; }}\n\
         {blame}\n\
         echo COMMIT\n\
         commit=$({log} | grep '^commit ' | tail -n 1 | cut -d' ' -f2)\n\
         {blame_commit} | tee \"$XDG_DATA_HOME/commit\"\n\
         task=$(sed -n 's/^ *task #\\([a-z0-9]*\\) .*/\\1/p' \"$XDG_DATA_HOME/commit\")\n\
         echo SHOW\n\
         {show}\n\
         echo SEARCH\n\
         {search}\n"
    );
    std::fs::write(data.join("look-up"), script).unwrap();
    let last = world.wf.add(&["--title", "Change the greeting"]);
    start_session(&world, &last);
    world.sessions_ended(&["coder submitted"; 3]).await;

    let found = std::fs::read_to_string(data.join("found")).unwrap();
    let (blamed, found) = found.split_once("COMMIT\n").expect(&found);
    assert!(blamed.contains("Add a greeting"), "{blamed}");
    assert!(blamed.contains("hi, as hello is too long"), "{blamed}");
    assert!(blamed.contains("greets in one word"), "{blamed}");
    assert!(
        blamed.contains("open it there: `wf session watch"),
        "{blamed}"
    );
    let (commit, found) = found.split_once("SHOW\n").expect(found);
    assert!(commit.contains("Add a greeting"), "{commit}");
    assert!(commit.contains("hi, as hello is too long"), "{commit}");
    assert!(commit.contains("greets in one word"), "{commit}");
    let (shown, searched) = found.split_once("SEARCH\n").expect(found);
    assert!(shown.contains("Add a greeting"), "{found}");
    assert!(shown.contains("hi, as hello is too long"), "{found}");
    assert!(shown.contains("greets in one word"), "{found}");
    assert!(searched.contains("Add a greeting"), "{found}");
}

#[tokio::test(flavor = "multi_thread")]
async fn wf_blame_leads_from_a_line_to_the_reports_and_the_passage_of_the_session_that_wrote_it() {
    // The session waits for the snapshot of its first block, as an agent that writes on for a
    // while after its calls. Its second block changes another line of the file, which the snapshot
    // at its last comment has.
    let script = "\
say One word, as the greeting has to fit the badge.
tool Write hello.txt
sh printf 'hi\\nbye\\n' > hello.txt && git add hello.txt && git commit -q -m hello
say Wrote the greeting.
sh until grep -q '\"at\":\"block\"' \"$WF_DATA_DIR\"/*/transcripts/$WF_SESSION.jsonl; do sleep 0.05; done
wf comment {item} \"kept it to one word\"
say Now the farewell.
tool Change hello.txt
sh printf 'hi\\nsee you\\n' > hello.txt && git commit -q -a -m farewell
wf comment {item} \"a farewell for the way out\"
wf work submit --note \"greets and parts\"
";
    let world = World::new(script).await;
    let item = world.wf.add(&["--title", "Add a greeting"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    world.pull();

    let line = world.wf(&["blame", "hello.txt:1"]);
    assert_eq!(line["origin"]["kind"], "merged", "{line}");
    assert_eq!(line["task"]["title"], "Add a greeting", "{line}");
    let reports: Vec<_> = line["sessions"][0]["reports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|report| (report["kind"].as_str().unwrap(), &report["text"]))
        .collect();
    assert_eq!(
        reports,
        [
            ("report", &Value::from("kept it to one word")),
            ("report", &Value::from("a farewell for the way out")),
            ("note", &Value::from("greets and parts")),
        ]
    );
    let passage = &line["passage"];
    assert_eq!(
        passage["before"],
        serde_json::json!([
            {"kind": "message", "text": "One word, as the greeting has to fit the badge."}
        ]),
        "{line}"
    );
    assert_eq!(passage["after"][0]["text"], "Wrote the greeting.", "{line}");
    assert_eq!(line["not_found_in"], serde_json::json!([]), "{line}");

    // The command it names shows the transcript from that passage on.
    let open: Vec<&str> = passage["open"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .skip(1)
        .collect();
    let opened = world.wf.run(&open);
    assert!(opened.contains("One word, as the greeting"), "{opened}");
    assert!(opened.contains("Wrote the greeting"), "{opened}");

    // The other line is from the later block, and the reports come before its passage.
    let shown = world.wf.run(&["blame", "hello.txt:2"]);
    let place = |text: &str| {
        shown
            .find(text)
            .unwrap_or_else(|| panic!("no `{text}` in {shown}"))
    };
    assert!(place("Add a greeting") < place("kept it to one word"));
    assert!(place("greets and parts") < place("Now the farewell."));
    assert!(!shown.contains("has to fit the badge"), "{shown}");

    // Without the transcript the task and the reports are still told, and why there is no more.
    let session = line["sessions"][0]["id"].as_str().unwrap();
    let transcripts = world.bare().parent().unwrap().join("transcripts");
    std::fs::remove_file(transcripts.join(format!("{session}.jsonl"))).unwrap();
    let line = world.wf(&["blame", "hello.txt:1"]);
    assert_eq!(line["passage"], Value::Null, "{line}");
    assert_eq!(line["not_found_in"][0]["why"], "no_transcript", "{line}");
    assert_eq!(
        line["sessions"][0]["reports"][0]["text"], "kept it to one word",
        "{line}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_item_with_a_live_session_is_not_started_twice() {
    let world = World::new("hang\n").await;
    let item = world.wf.add(&["--title", "Busy"]);
    start_session(&world, &item);
    let message = world
        .wf
        .fail(&["session", "start", short(&item), "--agent", "coder"]);
    let sessions = world.sessions();
    assert_eq!(sessions.len(), 1);
    let session = sessions[0]["id"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "#{} already has a live work session, @",
            short(&item)
        )),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "/coder/{}\n\n  stop it first:  wf session stop\n",
            short(session)
        )),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_that_waits_for_its_dependency_is_not_started_by_hand() {
    let world = World::new("hang\n").await;
    let first = world.wf.add(&["--title", "Pick a hash", "--draft"]);
    let task = world.wf.add(&["--title", "Sync feeds", "--draft"]);
    world
        .wf
        .run(&["task", "link", short(&task), "--depends-on", short(&first)]);
    world.wf.run(&["task", "open", short(&task)]);
    let message = world
        .wf
        .fail(&["session", "start", short(&task), "--agent", "coder"]);
    assert!(
        message.contains(&format!(
            "#{} is blocked: it depends on #{} (draft), which is not done",
            short(&task),
            short(&first)
        )),
        "{message}"
    );
    assert!(world.sessions().is_empty());
    assert_eq!(world.item(&task)["state"], "open");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_token_acts_for_the_session_and_never_for_the_principal() {
    use wf_core::event::{Commented, EventBody, Reviewed, TaskMoved};
    use wf_core::identity::Actor;
    use wf_core::item::TaskState;
    use wf_core::session::Verdict;
    use wf_daemon::caller::{Caller, Token};
    use wf_daemon::client::{ClientError, DaemonClient};

    let script = "\
sh printf %s \"$WF_SESSION_TOKEN\" > \"$FAKE_AGENT_SCRIPT.token\"
hang
";
    let world = World::new(script).await;
    let item_text = world.wf.add(&["--title", "Guarded"]);
    start_session(&world, &item_text);
    let leaked = world.scripts["fake-coder"].with_extension("txt.token");
    world
        .wait("the token", |_| {
            std::fs::metadata(&leaked).is_ok_and(|file| file.len() > 0)
        })
        .await;
    let token: Token = std::fs::read_to_string(&leaked).unwrap().parse().unwrap();
    let socket = world.wf.root.path().join("run/workforce/daemon.sock");
    let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
    let item: wf_core::id::TaskId = item_text.parse().unwrap();
    let session_text = world.sessions()[0]["id"].as_str().unwrap().to_string();
    let session = session_text.parse().unwrap();

    let connect = {
        let socket = socket.clone();
        move |token: Token| DaemonClient::connect(&socket, Some(token))
    };
    let mut client = connect(token.clone()).unwrap().expect("a daemon");
    assert_eq!(client.caller(), Caller::Session { workforce, session });

    let comment = client
        .author(
            workforce,
            EventBody::Commented(Commented::plain(item.into(), "as the agent")),
        )
        .unwrap();
    assert!(
        matches!(&comment.content.actor, Actor::Agent { session: acting, .. } if *acting == session),
        "{:?}",
        comment.content.actor
    );
    let approve = EventBody::Reviewed(Reviewed {
        task: item,
        commit: None,
        verdict: Verdict::Approve,
        because: None,
        round_limit_reached: None,
    });
    let refused = client.author(workforce, approve).unwrap_err();
    assert!(refused.to_string().contains("review"), "{refused}");
    let finish = EventBody::TaskMoved(TaskMoved {
        task: item,
        to: TaskState::Done,
        by_session: None,
        because: None,
    });
    assert!(client.author(workforce, finish).is_err());
    // Transcripts are open to every member, so `wf blame` reads them in a session too: this one is
    // refused only because it is no other device's.
    let transcript = client.follow_transcript(workforce, session);
    assert!(
        matches!(&transcript, Err(ClientError::Failed(failure)) if failure.to_string().contains("is no copy")),
        "{transcript:?}"
    );
    let answer = client.answer_permission(workforce, session, 0, wf_harness::Permission::Allow);
    assert!(
        matches!(&answer, Err(ClientError::Failed(failure)) if failure.to_string().contains("only the principal")),
        "{:?}",
        answer.map(|_| ())
    );
    assert!(
        client
            .stop_session(workforce, session, AfterStop::Hold)
            .is_err()
    );

    // The principal's CLI still can, and the token is over with its session.
    world.wf.run(&["session", "stop", short(&session_text)]);
    assert_eq!(world.ended_session().await["status"], "cancelled");
    // The token goes as the session's task stops its harness, after the end is written.
    world
        .wait("the token to be refused", |_| {
            matches!(connect(token.clone()), Err(ClientError::Unrecognized))
        })
        .await;
}

/// A command whose output another process keeps open, as an agent that inherited it did, fails
/// the test with what it ran instead of blocking it.
#[test]
fn a_command_that_runs_past_its_limit_fails_with_what_it_ran() {
    let failure = std::panic::catch_unwind(|| {
        common::output_within(
            Command::new("sh").args(["-c", "sleep 5 & exit 0"]),
            Duration::from_millis(500),
        )
    })
    .unwrap_err();
    let message = failure.downcast_ref::<String>().unwrap();
    assert!(message.contains("sleep 5 & exit 0"), "{message}");
    assert!(message.contains("did not finish"), "{message}");
}

/// A machine that stalls for a moment, here as a command that sleeps, fails no wait that has time
/// left.
#[tokio::test]
async fn a_poll_that_does_not_finish_is_tried_again() {
    let mut polls = 0;
    let limits = WaitLimits {
        wait: WAIT_LIMIT,
        poll: Duration::from_millis(200),
    };
    let reached = poll_until("the second poll", limits, || {
        polls += 1;
        if polls == 1 {
            output(Command::new("sleep").arg("60"));
        }
        Some(polls)
    })
    .await;
    assert_eq!(reached, Ok(2));
}

#[tokio::test]
async fn a_wait_whose_polls_do_not_finish_says_so_and_what_it_waited_for() {
    let limits = WaitLimits {
        wait: Duration::from_millis(500),
        poll: Duration::from_millis(200),
    };
    let message = poll_until("the merge", limits, || {
        output(Command::new("sleep").arg("60"));
        Some(())
    })
    .await
    .unwrap_err();
    assert!(message.contains("waiting for the merge"), "{message}");
    assert!(message.contains("polls did not finish"), "{message}");
    assert!(message.contains(r#""sleep" "60""#), "{message}");
}

#[tokio::test]
async fn a_command_that_runs_past_its_limit_is_stopped_with_what_it_started() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("started.pid");
    // A command stopped before it started anything shows nothing, so it is run until it did.
    let started: i32 = poll_until("the command to start another", WAIT_LIMITS, || {
        let mut command = Command::new("sh");
        command
            .args(["-c", "sleep 60 & echo $! > \"$0\"; wait"])
            .arg(&file);
        common::finish_within(&mut command, Duration::from_millis(500)).unwrap_err();
        std::fs::read_to_string(&file).ok()?.trim().parse().ok()
    })
    .await
    .unwrap();
    poll_until("what it started to end", WAIT_LIMITS, || {
        (!is_running(started)).then_some(())
    })
    .await
    .unwrap();
}

#[test]
fn what_the_tests_spawn_inherits_no_descriptor_another_thread_just_opened() {
    // A pipe as std has it on macOS between making it and setting close-on-exec on it.
    let mut ends = [0; 2];
    // SAFETY: `pipe` writes two descriptors into the array it is given.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    let mut probe = Command::new("sh");
    probe.args([
        "-c",
        r#"for path in /dev/fd/*; do echo "${path##*/}"; done"#,
    ]);
    common::inherit_only_stdio(&mut probe);
    let held = String::from_utf8(common::output(&mut probe).stdout).unwrap();
    for end in ends {
        // SAFETY: both ends are this test's, and closed once.
        unsafe { libc::close(end) };
    }
    // Only stdin, stdout, stderr and the listing, which holds its directory open as the lowest
    // free descriptor.
    let held: Vec<i32> = held.lines().filter_map(|line| line.parse().ok()).collect();
    assert_eq!(held, [0, 1, 2, 3], "the pipe {ends:?} reached the child");
}

/// Adds `checks`, `[[merge.check]]` tables, to the policy.
fn add_checks(world: &World, checks: &str) {
    let policy = world.wf.run(&["policy", "show"]);
    let path = world.wf.root.path().join("checked-policy.toml");
    std::fs::write(&path, format!("{policy}\n{checks}")).unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
}

/// A check `name` that appends a line to a file each time it runs, then runs `then` in the check
/// worktree. Returns the check and the file.
fn counted_check(world: &World, name: &str, then: &str) -> (String, PathBuf) {
    let runs = world.wf.root.path().join(format!("{name}-runs.txt"));
    let check = format!(
        "[[merge.check]]\nname = \"{name}\"\nrun = [\"sh\", \"-c\", '''echo ran >> \"{}\"; {then}''']\n",
        runs.display()
    );
    (check, runs)
}

/// The runs of the checks the log says, in its order.
fn logged_check_runs(world: &World) -> Vec<wf_core::event::CheckRun> {
    logged_events(world)
        .into_iter()
        .filter_map(|event| {
            let EventBody::CheckRun(run) = event.content.body else {
                return None;
            };
            Some(run)
        })
        .collect()
}

fn runs(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.lines().count())
}

/// The comments of `kind` on the item whose text has `needle`.
fn comments_with(world: &World, item: &str, kind: &str, needle: &str) -> Vec<String> {
    comments(&world.item(item))
        .as_array()
        .unwrap()
        .iter()
        .filter(|note| note["kind"] == kind)
        .filter_map(|note| note["text"].as_str())
        .filter(|text| text.contains(needle))
        .map(str::to_string)
        .collect()
}

const ADD_HELLO: &str = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf work submit
";

#[tokio::test(flavor = "multi_thread")]
async fn checks_that_pass_let_the_work_merge_and_a_moved_target_is_checked_again() {
    let world = World::new(ADD_HELLO).await;
    let repository = world.wf.repository.clone();
    let moved = world.wf.root.path().join("moved");
    // The first run, at the submission, moves main, as another merge would while the checks run.
    let (check, check_runs) = counted_check(
        &world,
        "hello",
        &format!(
            "test -f hello.txt || exit 1; [ -f \"{moved}\" ] && exit 0; touch \"{moved}\"; \
             echo moved > \"{repo}/moved.txt\" && git -C \"{repo}\" add moved.txt && \
             git -C \"{repo}\" -c commit.gpgsign=false commit -q -m moved && git -C \"{repo}\" push -q",
            moved = moved.display(),
            repo = repository.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    for _ in 0..100 {
        if world.item(&item)["state"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        world.item(&item)["state"],
        "done",
        "{:#}",
        comments(&world.item(&item))
    );
    assert_eq!(
        runs(&check_runs),
        2,
        "at the submission, then on the merge with the moved target"
    );
    world.pull();
    for file in ["hello.txt", "moved.txt"] {
        assert!(repository.join(file).exists(), "{file} is on main");
    }
    let subject = git_in(&repository, &["log", "-1", "--format=%s", "main"]);
    assert!(subject.starts_with("Merge #"), "{subject}");
    let checked_in = std::fs::read_dir(world.wf.data.join("workforce"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("check"))
        .find(|path| path.is_dir())
        .expect("the check worktree of the workforce");
    assert!(checked_in.join("hello.txt").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_at_the_target_of_its_task_and_its_work_is_rebased_checked_and_merged_there()
 {
    let script = "\
sh git rev-parse HEAD > \"$XDG_DATA_HOME/started\"
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
sh touch \"$XDG_DATA_HOME/committed\"
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
wf work submit
";
    let world = World::new(script).await;
    let (check, check_runs) = counted_check(&world, "release", "test -f release.txt");
    add_checks(&world, &check);
    let first = world.push_target("release", "main");
    // What only `main` has must not come into the work.
    world.push_file("main.txt", "main\n", "main moves on");
    let main = git_in(&world.bare(), &["rev-parse", "main"]);
    let item = world.add_into("release", "Add hello");
    start_session(&world, &item);
    world
        .wait("the agent to commit", |world| {
            world.wf.data.join("committed").exists()
        })
        .await;
    let started = std::fs::read_to_string(world.wf.data.join("started")).unwrap();
    assert_eq!(started.trim(), first, "the session starts at release");

    let second = world.push_target("release", "release");
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    let commit = session["commit"].as_str().unwrap();
    let bare = world.bare();
    assert_eq!(
        git_in(&bare, &["rev-parse", &format!("{commit}^")]),
        second,
        "the work is on top of release as it is now"
    );
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(runs(&check_runs), 1, "at the submission");
    assert_eq!(
        git_in(&bare, &["rev-parse", "release^1", "release^2"]),
        format!("{second}\n{commit}")
    );
    assert_eq!(git_in(&bare, &["rev-parse", "main"]), main, "main stays");
    let diff = world.wf.json(&["task", "diff", short(&item)]);
    let committed = diff["committed"].as_str().unwrap();
    assert!(
        committed.contains("hello.txt") && !committed.contains("release.txt"),
        "against release: {diff}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_merge_into_one_target_leaves_the_approved_work_of_another_checked() {
    let world = World::new(ADD_HELLO).await;
    let (check, check_runs) = counted_check(&world, "hello", "test -f hello.txt");
    add_checks(&world, &check);
    let main = git_in(&world.bare(), &["rev-parse", "main"]);
    world.push_target("release", "main");
    let into_main = world.wf.add(&["--title", "For main", "--review", "manual"]);
    start_session(&world, &into_main);
    world.sessions_ended(&["coder submitted"]).await;
    assert_eq!(runs(&check_runs), 1);
    let submitted = world.sessions()[0]["commit"].as_str().unwrap().to_string();

    let into_release = world.add_into("release", "For release");
    start_session(&world, &into_release);
    world
        .wait("the merge into release", |world| {
            world.item(&into_release)["state"] == "done"
        })
        .await;
    assert_eq!(runs(&check_runs), 2, "the work for release has its own");
    assert_eq!(git_in(&world.bare(), &["rev-parse", "main"]), main);
    let release = git_in(&world.bare(), &["rev-parse", "release"]);

    let (mut client, workforce) = world.principal_client();
    let commit = wf_core::session::CommitId::Git(submitted.parse().unwrap());
    client
        .author(
            workforce,
            verdict(into_main.parse().unwrap(), commit, Verdict::Approve),
        )
        .unwrap();
    world
        .wait("the merge into main", |world| {
            world.item(&into_main)["state"] == "done"
        })
        .await;
    assert_eq!(runs(&check_runs), 2, "nothing is checked again");
    assert_eq!(git_in(&world.bare(), &["rev-parse", "main^1"]), main);
    assert_eq!(git_in(&world.bare(), &["rev-parse", "release"]), release);
}

#[tokio::test(flavor = "multi_thread")]
async fn work_starts_from_and_merges_into_the_checkouts_branch_that_a_task_names() {
    let script = "\
sh \"$WF_BIN\" task add --draft --title Later --target nowhere 2> \"$XDG_DATA_HOME/refused\" || true
sh \"$WF_BIN\" task add --draft --title Next --target release
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf work submit
";
    let world = World::new(script).await;
    let repository = &world.wf.repository;
    git_in(repository, &["branch", "release"]);
    let item = world
        .wf
        .add(&["--title", "Add hello", "--target", "release"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let refused = std::fs::read_to_string(world.wf.data.join("refused")).unwrap();
    assert!(refused.contains("there is no branch nowhere"), "{refused}");
    assert!(refused.contains("ask your principal"), "{refused}");
    let next = world.wf(&["task", "list", "--state", "draft"]);
    assert_eq!(next[0]["title"], "Next", "{next}");
    assert_eq!(next[0]["target"], "release", "{next}");

    world.wf(&["task", "list"]);
    assert!(git_in(repository, &["ls-tree", "release", "hello.txt"]).contains("hello.txt"));
    assert_eq!(git_in(repository, &["ls-tree", "main", "hello.txt"]), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_target_holds_back_only_its_own_tasks_until_it_is_pushed() {
    let world = World::new(ADD_HELLO).await;
    let held = world.add_into("release", "For release");
    let error = world
        .wf
        .fail(&["session", "start", short(&held), "--agent", "coder"]);
    assert!(error.contains("no branch release"), "{error}");
    let free = world.wf.add(&["--title", "For main"]);
    world.automate("coder", "work");
    world.ended_session().await;
    world
        .wait("the work for main", |world| {
            world.item(&free)["state"] == "done"
        })
        .await;
    world
        .wait("the inbox to say what is missing", |world| {
            inbox(world)
                .iter()
                .any(|entry| entry["kind"] == "missing_target")
        })
        .await;
    let entries = inbox(&world);
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0]["what"]
            .as_str()
            .unwrap()
            .contains("`git push wf release`"),
        "{entries:?}"
    );
    assert_eq!(world.sessions().len(), 1, "none started for release");
    assert_eq!(world.item(&held)["state"], "open");

    world.push_target("release", "main");
    world.sessions_ended(&["coder submitted"; 2]).await;
    world
        .wait("the work for release", |world| {
            world.item(&held)["state"] == "done"
        })
        .await;
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
    assert!(git_in(&world.bare(), &["ls-tree", "release", "hello.txt"]).contains("hello.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_item_says_which_merge_check_runs_while_it_runs_and_nothing_once_merged() {
    let world = World::new(ADD_HELLO).await;
    let repository = world.wf.repository.clone();
    let (moved, go) = (
        world.wf.root.path().join("moved"),
        world.wf.root.path().join("go"),
    );
    // The run at the submission moves main, so that the merge is checked again; that run waits
    // for `go`, a minute at most.
    let (check, check_runs) = counted_check(
        &world,
        "held",
        &format!(
            "test -f hello.txt || exit 1; if [ ! -f \"{moved}\" ]; then touch \"{moved}\"; \
             echo moved > \"{repo}/moved.txt\" && git -C \"{repo}\" add moved.txt && \
             git -C \"{repo}\" -c commit.gpgsign=false commit -q -m moved && \
             git -C \"{repo}\" push -q; exit 0; fi; \
             for _ in $(seq 600); do [ -f \"{go}\" ] && exit 0; sleep 0.1; done; exit 1",
            moved = moved.display(),
            go = go.display(),
            repo = repository.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge to run its check", |world| {
            runs(&check_runs) == 2 && world.item(&item)["merging"]["step"] == "checking"
        })
        .await;
    let merging = &world.item(&item)["merging"];
    assert_eq!(
        (&merging["check"], &merging["number"], &merging["of"]),
        (&"held".into(), &1.into(), &1.into()),
        "{merging}"
    );
    let shown = world.wf.run(&["task", "show", short(&item)]);
    assert!(
        shown.contains("merging: checks running · held (1 of 1), "),
        "{shown}"
    );

    std::fs::write(&go, "").unwrap();
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert!(world.item(&item)["merging"].is_null());
    let shown = world.wf.run(&["task", "show", short(&item)]);
    assert!(!shown.contains("merging:"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_item_says_a_failed_check_runs_again_on_the_target_while_it_does() {
    let world = World::new(ADD_HELLO).await;
    let repository = world.wf.repository.clone();
    let (moved, go) = (
        world.wf.root.path().join("moved"),
        world.wf.root.path().join("go"),
    );
    // The run at the submission passes and moves main, so that the merge is checked again; there
    // it fails, and its run on main's own tree, which lacks hello.txt, waits for `go`, a minute
    // at most, and fails too.
    let (flaky, _) = counted_check(
        &world,
        "flaky",
        &format!(
            "if [ ! -f hello.txt ]; then \
             for _ in $(seq 600); do [ -f \"{go}\" ] && exit 1; sleep 0.1; done; exit 1; fi; \
             if [ ! -f \"{moved}\" ]; then touch \"{moved}\"; \
             echo moved > \"{repo}/moved.txt\" && git -C \"{repo}\" add moved.txt && \
             git -C \"{repo}\" -c commit.gpgsign=false commit -q -m moved && \
             git -C \"{repo}\" push -q; exit 0; fi; exit 1",
            moved = moved.display(),
            go = go.display(),
            repo = repository.display()
        ),
    );
    let (fine, _) = counted_check(&world, "fine", "true");
    add_checks(&world, &format!("{flaky}\n{fine}"));
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the failed check to run on the target", |world| {
            world.item(&item)["merging"]["step"] == "checking_target"
        })
        .await;
    assert_eq!(world.item(&item)["merging"]["check"], "flaky");
    let shown = world.wf.run(&["task", "show", short(&item)]);
    assert!(
        shown.contains("merging: checks running · flaky on the target alone, "),
        "{shown}"
    );

    std::fs::write(&go, "").unwrap();
    world
        .wait("the failure on the target to be told", |world| {
            !comments_with(world, &item, "blocker", "`flaky`").is_empty()
        })
        .await;
    world
        .wait("the merge to end", |world| {
            world.item(&item)["merging"].is_null()
        })
        .await;
    let shown = world.item(&item);
    assert_eq!(
        (&shown["state"], &shown["waiting"][0]["kind"]),
        (&"merging".into(), &"blocker".into()),
        "{shown}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_the_work_breaks_goes_back_to_the_same_session_before_any_review() {
    // The first submission breaks the check; what the daemon says back is the next prompt.
    let script = "\
sh echo x > broken.txt && git add broken.txt && git commit -q -m break
wf work submit
turn
sh git rm -q broken.txt && git commit -q -m unbreak
wf comment {item} \"fixed\" --resolve-change-requests
wf work submit
";
    let world = World::new(script).await;
    let (check, check_runs) = counted_check(&world, "unbroken", "! test -f broken.txt");
    add_checks(&world, &check);
    let main = git_in(&world.bare(), &["rev-parse", "main"]);
    let item = world.wf.add(&["--title", "Break it"]);
    let session = start_session(&world, &item);
    world
        .wait("the failed check to be told", |world| {
            !comments_with(world, &item, "change_request", "`unbroken`").is_empty()
        })
        .await;
    let requests = comments_with(&world, &item, "change_request", "`unbroken`");
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0];
    assert!(
        request.starts_with("The check `unbroken` fails on the merge into main."),
        "{request}"
    );
    for part in [
        "Command: `sh -c ",
        "Tree: ",
        "Sandbox: none",
        "Log: ",
        "check-logs/unbroken/",
    ] {
        assert!(request.contains(part), "{part} in {request}");
    }
    // The same session fixes it, and its second submission passes the checks and ends it.
    world.ended_session().await;
    world
        .wait("the second submission", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(world.sessions().len(), 1, "the same session went on");
    let transcript = world
        .wf
        .run(&["session", "watch", short(&session), "--no-follow"]);
    assert!(
        transcript.contains("Your submission was not sent to review: its checks failed"),
        "{transcript}"
    );
    assert_ne!(git_in(&world.bare(), &["rev-parse", "main"]), main);
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
    // The failed run, and main itself to tell whose fault it was; the fixed work is main's tree,
    // which passed.
    assert_eq!(runs(&check_runs), 2);
    // What each run took is in the log: the failure with its run on main. The fix, whose tree
    // passed on main already, and the merge of that tree run no check, so they write no run.
    let outcomes: Vec<_> = logged_check_runs(&world)
        .into_iter()
        .map(|run| (run.stage, run.checks[0].outcome))
        .collect();
    let submitted = CheckStage::Submission {
        session: session.parse().unwrap(),
    };
    assert!(
        matches!(
            outcomes[..],
            [(stage, CheckOutcome::Failed { target_ms: Some(_), .. })] if stage == submitted
        ),
        "{outcomes:?}"
    );
    let shown = world.wf.run(&["task", "show", &item]);
    assert!(
        shown.contains("checks 1 run in ")
            && shown.contains("(1 at submission, 0 at the merge): unbroken "),
        "{shown}"
    );
    assert!(!shown.contains("skipped"), "{shown}");
}

#[tokio::test(flavor = "multi_thread")]
async fn passing_checks_end_the_session_submitted_and_the_merge_reuses_the_pass() {
    let world = World::new(ADD_HELLO).await;
    let (check, check_runs) = counted_check(&world, "hello", "test -f hello.txt");
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert!(
        world
            .sessions()
            .iter()
            .all(|session| session["status"] == "submitted")
    );
    // On the merge of the submission; the merge of the same tree runs nothing, and writes no
    // run.
    assert_eq!(runs(&check_runs), 1);
    let checked: Vec<_> = logged_check_runs(&world)
        .into_iter()
        .map(|run| (run.stage, run.checks))
        .collect();
    assert!(
        matches!(
            &checked[..],
            [(CheckStage::Submission { .. }, submitted)]
                if matches!(submitted[0].outcome, CheckOutcome::Passed { .. })
                && submitted[0].name.as_str() == "hello"
        ),
        "{checked:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_at_the_merge_runs_in_the_sandbox_of_agents() {
    let world = World::new(ADD_HELLO).await;
    // Not the `off` of other tests, so that the sandbox told is the one of `[sandbox]`.
    world.replace_machine_config("[sandbox]\nkind = \"external\"\n");
    let repository = world.wf.repository.clone();
    // The run at the submission passes and moves main, so that the merge is another tree; that
    // one fails.
    let (check, check_runs) = counted_check(
        &world,
        "unmoved",
        &format!(
            "test -f moved.txt && exit 1; \
             echo moved > \"{repo}/moved.txt\" && git -C \"{repo}\" add moved.txt && \
             git -C \"{repo}\" -c commit.gpgsign=false commit -q -m moved && git -C \"{repo}\" push -q",
            repo = repository.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the blocker", |world| {
            !comments_with(world, &item, "blocker", "`unmoved`").is_empty()
        })
        .await;
    let blocker = &comments_with(&world, &item, "blocker", "`unmoved`")[0];
    assert!(blocker.contains("Sandbox: the machine's own"), "{blocker}");
    assert_eq!(
        runs(&check_runs),
        3,
        "at the submission, then on the merge with the moved target and on main itself"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_and_checks_run_in_nono_with_the_profile_of_the_workforce_or_of_the_agent() {
    let world = World::agents(&[("coder", ADD_HELLO), ("other", "say hi\n")]).await;
    let seen = world.wf.root.path().join("seen.txt");
    // What it runs, where, and what the profile of the principal adds.
    let record = format!(
        "for last; do :; done\necho \"$1 $last in $PWD: $(grep -o '[a-z]*\\.example' \"$profile\")\" >> \"{}\"\n",
        seen.display()
    );
    let status = world.wf(&["status"]);
    let more = format!(
        "[sandbox.profiles]\ndefault = \"nobody\"\n{} = \"every\"\n\
         [agent.other]\nsandbox_profile = \"own\"\n",
        status["id"].as_str().unwrap()
    );
    for name in ["every", "own"] {
        let allows = format!(r#"{{"network": {{"allow_domain": ["{name}.example"]}}}}"#);
        world.nono_profile(name, &allows);
    }
    world.in_nono(&record, &more);
    add_checks(
        &world,
        "[[merge.check]]\nname = \"hello\"\nrun = [\"sh\", \"-c\", \"test -f hello.txt\"]\n",
    );
    let line_with = |what: &str| {
        let seen = std::fs::read_to_string(&seen).unwrap();
        seen.lines()
            .find(|line| line.contains(what))
            .unwrap_or_else(|| panic!("{what}: {seen}"))
            .to_string()
    };

    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let agent = line_with("fake-acp-agent");
    assert!(agent.contains("/repos/"), "{agent}");
    assert!(agent.ends_with("every.example"), "{agent}");
    let check = line_with("test -f hello.txt");
    assert!(check.contains("/check: every.example"), "{check}");

    std::fs::write(&seen, "").unwrap();
    let item = world.wf.add(&["--title", "Say hi"]);
    world.wf(&["session", "start", short(&item), "--agent", "other"]);
    world
        .wait("the other agent", |world| {
            world.transcript(&item).contains("hi")
        })
        .await;
    let own = line_with("fake-acp-agent");
    assert!(own.ends_with("own.example"), "{own}");
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_in_nono_are_told_how_to_find_out_why_something_is_refused() {
    let world = World::new("say hi\n").await;
    world.in_nono("", "");
    let item = world.wf.add(&["--title", "Say hi"]);
    let session = start_session(&world, &item);
    world
        .wait("the answer", |world| world.transcript(&item).contains("hi"))
        .await;
    let transcript = transcript_file(&world, &session);
    assert!(transcript.contains("nono why --self"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_does_not_start_without_a_sandbox_that_holds() {
    let world = World::new("sh touch ran\n").await;
    let item = world.wf.add(&["--title", "Not confined"]);
    let config = machine_config_of(&world.wf);
    let start = || {
        world
            .wf
            .fail(&["session", "start", short(&item), "--agent", "coder"])
    };

    std::fs::write(&config, "").unwrap();
    let error = start();
    assert!(error.contains("wf sandbox init"), "{error}");

    world.in_nono("", "");
    write_nono(&world.wf.bin, "exec \"$@\"\n");
    let error = start();
    assert!(error.contains("can read wf's keys"), "{error}");
    assert!(world.sessions().is_empty(), "no session was written");

    world.in_nono("", "");
    start_session(&world, &item);
    world.ended_session().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_passed_runs_again_once_a_nono_profile_changed() {
    let world = World::new(ADD_HELLO).await;
    let policy = world.wf.run(&["policy", "show"]);
    let path = world.wf.root.path().join("reviewed-policy.toml");
    std::fs::write(
        &path,
        policy.replace("review = \"none\"\n", "review = \"manual\"\n"),
    )
    .unwrap();
    world.wf.run(&["policy", "apply", path.to_str().unwrap()]);
    world.in_nono("", "");
    let (check, check_runs) = counted_check(&world, "counted", "true");
    add_checks(&world, &check);
    let submitted = |title: &'static str| {
        let world = &world;
        async move {
            let item = world.wf.add(&["--title", title]);
            start_session(world, &item);
            world
                .wait("the review", |world| world.item(&item)["state"] == "review")
                .await;
            item
        }
    };

    let item = submitted("Unchanged").await;
    assert_eq!(runs(&check_runs), 1);
    world.nono_profile("default", r#"{"network": {"allow_domain": ["docs.rs"]}}"#);
    world.wf.run(&["review", short(&item), "--approve"]);
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(runs(&check_runs), 2, "the target did not move");
}

#[tokio::test(flavor = "multi_thread")]
async fn passing_checks_end_the_session_with_the_checked_commit_though_the_branch_moved() {
    let root = tempfile::tempdir().unwrap();
    let moved = root.path().join("moved");
    // The agent commits again while the checks run, and only then lets them finish.
    let script = format!(
        "{ADD_HELLO}sh echo later > later.txt && git add later.txt && git commit -q -m later && \
         touch \"{}\"\n",
        moved.display()
    );
    let world = World::new(&script).await;
    let (check, check_runs) = counted_check(
        &world,
        "hello",
        &format!(
            "test -f hello.txt && while [ ! -f \"{}\" ]; do sleep 0.1; done",
            moved.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    assert_eq!(
        runs(&check_runs),
        1,
        "the checks ran on the submission only"
    );
    let files = git_in(&world.bare(), &["ls-tree", "--name-only", "main"]);
    assert!(files.lines().any(|file| file == "hello.txt"), "{files}");
    assert!(!files.lines().any(|file| file == "later.txt"), "{files}");
}

#[tokio::test(flavor = "multi_thread")]
async fn submitting_answers_at_once_while_the_checks_run() {
    let script = "\
wf work submit
";
    let world = World::new(&format!(
        "sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello\n{script}"
    ))
    .await;
    let waiting = world.wf.root.path().join("go");
    let (check, _) = counted_check(
        &world,
        "slow",
        &format!(
            "while [ ! -f \"{}\" ]; do sleep 0.1; done",
            waiting.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    let session = start_session(&world, &item);
    world
        .wait("the submission to be answered", |world| {
            world
                .wf
                .run(&["session", "watch", short(&session), "--no-follow"])
                .contains("Checking #")
        })
        .await;
    // The checks have not passed yet: the session is live and the item is not in review.
    assert_eq!(world.item(&item)["state"], "active");
    std::fs::write(&waiting, "").unwrap();
    world.ended_session().await;
    world
        .wait("the work to merge", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
}

/// A check that, the first time it runs, leaves a child that sleeps, writes the child's pid to
/// `child` and waits for it; every later run writes to `seen` how `ps` sees that child: nothing
/// once it is gone, `Z` while it waits to be reaped.
fn check_leaving_a_child(world: &World, child: &Path, seen: &Path) -> String {
    let (child, seen) = (child.display(), seen.display());
    let (check, _) = counted_check(
        world,
        "leaves-a-child",
        &format!(
            "if [ -f \"{child}\" ]; then \
                 ps -o stat= -p \"$(cat \"{child}\")\" > \"{seen}.tmp\"; mv \"{seen}.tmp\" \"{seen}\"; \
             else \
                 sleep 120 & echo $! > \"{child}.tmp\"; mv \"{child}.tmp\" \"{child}\"; wait; \
             fi"
        ),
    );
    check
}

/// The pid in `file`, once the check wrote it.
async fn child_of_check(world: &World, file: &Path) -> libc::pid_t {
    world
        .wait("the check to start its child", |_| file.exists())
        .await;
    std::fs::read_to_string(file)
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Whether `pid` ends within a moment, given to `launchd` or init to reap it.
fn ends(pid: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: signal 0 only asks whether the process exists.
    while unsafe { libc::kill(pid, 0) } == 0 {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_session_stops_what_its_check_started_before_the_next_check_runs() {
    let world = World::new(ADD_HELLO).await;
    let (child, seen) = (
        world.wf.root.path().join("child.pid"),
        world.wf.root.path().join("seen.txt"),
    );
    add_checks(&world, &check_leaving_a_child(&world, &child, &seen));
    let first = world.wf.add(&["--title", "Leaves a child"]);
    let first_session = start_session(&world, &first);
    let pid = child_of_check(&world, &child).await;
    let second = world.wf.add(&["--title", "Checked next"]);
    start_session(&world, &second);
    world
        .wait("the second submission to be answered", |world| {
            world.transcript(&second).contains("Checking #")
        })
        .await;

    world.wf.run(&["session", "stop", short(&first_session)]);
    world.wait("the next check to run", |_| seen.exists()).await;
    let state = std::fs::read_to_string(&seen).unwrap();
    assert!(
        state.trim().is_empty() || state.trim().starts_with('Z'),
        "the child of the stopped check ran while the next check did: {state:?}"
    );
    assert!(ends(pid), "the child of the stopped check runs on");
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_daemon_stops_what_a_check_started() {
    let mut world = World::new(ADD_HELLO).await;
    let (child, seen) = (
        world.wf.root.path().join("child.pid"),
        world.wf.root.path().join("seen.txt"),
    );
    add_checks(&world, &check_leaving_a_child(&world, &child, &seen));
    let item = world.wf.add(&["--title", "Leaves a child"]);
    start_session(&world, &item);
    let pid = child_of_check(&world, &child).await;

    world.halt().await;
    assert!(ends(pid), "the child of the check outlives the daemon");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_checks_go_back_to_the_session_twice_then_wait_for_the_principal() {
    // Each round adds another broken file, so that each merge is a new tree.
    let round = "\
sh n=$(ls broken-* 2>/dev/null | wc -l | tr -d ' '); echo x > broken-$n.txt && git add . && git commit -q -m break
wf work submit
turn
";
    let resolving = "wf comment {item} \"tried again\" --resolve-change-requests\n";
    let script = format!("{round}{resolving}{round}{resolving}{round}");
    let world = World::new(&script).await;
    let (check, check_runs) = counted_check(&world, "unbroken", "! ls broken-* >/dev/null 2>&1");
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Break it again and again"]);
    start_session(&world, &item);
    for round in 1..=2 {
        world
            .wait(&format!("failed run {round} to be told"), |world| {
                comments_with(world, &item, "change_request", "`unbroken`").len() >= round
            })
            .await;
    }
    world
        .wait("the blocker", |world| {
            !comments_with(world, &item, "blocker", "`unbroken`").is_empty()
        })
        .await;
    world
        .wait("the blocker to park the session", |world| {
            world.sessions()[0]["status"] == "parked"
        })
        .await;
    assert_eq!(world.item(&item)["state"], "active");
    let blocker = &comments_with(&world, &item, "blocker", "`unbroken`")[0];
    assert!(blocker.starts_with("@ada "), "{blocker}");
    assert!(blocker.contains("after 2 failed runs"), "{blocker}");
    assert_eq!(
        comments_with(&world, &item, "change_request", "`unbroken`").len(),
        2,
        "the third failure is not told to the session"
    );
    let waiting = inbox(&world);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0]["kind"], "blocker", "{waiting:?}");
    assert_eq!(world.sessions().len(), 1, "one session made all three");
    // Three submissions, and main once: its pass is kept.
    assert_eq!(runs(&check_runs), 4);
}

/// Fills the disks as the daemon measures them. Checks fail while the file it returns is there.
fn fill_disk(world: &World) -> PathBuf {
    let full = world.wf.root.path().join("disk-full");
    std::fs::write(&full, "").unwrap();
    world.daemon().measure_disks_as_full(true);
    full
}

/// Has space on the disks again, and a dispatcher pass find it.
fn free_disk(world: &World, full: &Path) {
    std::fs::remove_file(full).unwrap();
    world.daemon().measure_disks_as_full(false);
    world
        .wf
        .add(&["--title", "Wakes the dispatcher", "--draft"]);
}

fn inbox_has(world: &World, title: &str) -> bool {
    inbox(world).iter().any(|entry| entry["title"] == title)
}

/// Asserts that nothing on `item` or in the log says that a check failed.
fn assert_no_check_failure(world: &World, item: &str) {
    for kind in ["change_request", "blocker"] {
        let told = comments_with(world, item, kind, "");
        assert!(told.is_empty(), "{told:?}");
    }
    let failed: Vec<_> = logged_check_runs(world)
        .into_iter()
        .flat_map(|run| run.checks)
        .filter(|check| matches!(check.outcome, CheckOutcome::Failed { .. }))
        .collect();
    assert!(failed.is_empty(), "{failed:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_at_submission_on_a_full_disk_runs_again_once_there_is_space() {
    let world = World::new(ADD_HELLO).await;
    let full = fill_disk(&world);
    let (check, check_runs) = counted_check(
        &world,
        "roomy",
        &format!("! test -e \"{}\"", full.display()),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world
        .wait("the full disk to show in the inbox", |world| {
            inbox_has(world, "The disk is full")
        })
        .await;
    let entries = inbox(&world);
    let what = entries[0]["what"].as_str().unwrap();
    assert!(what.contains("the check `roomy` did not pass"), "{what}");
    world
        .dispatched(|world| {
            world.wf.add(&["--title", "Another draft", "--draft"]);
        })
        .await;
    assert_eq!(runs(&check_runs), 1, "it waits while the disk is full");
    assert_no_check_failure(&world, &item);

    free_disk(&world, &full);
    world.ended_session().await;
    world
        .wait("the work to merge", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(runs(&check_runs), 2);
    assert_eq!(world.sessions().len(), 1, "the same session waited");
    assert_no_check_failure(&world, &item);
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_at_the_merge_on_a_full_disk_runs_again_once_there_is_space() {
    let world = World::new(ADD_HELLO).await;
    let full = fill_disk(&world);
    let repository = world.wf.repository.clone();
    // The run at the submission passes and moves main, so that the merge is another tree, whose
    // check fails while the disk is full.
    let (check, check_runs) = counted_check(
        &world,
        "roomy",
        &format!(
            "if test -f moved.txt; then ! test -e \"{full}\"; exit; fi; \
             echo moved > \"{repo}/moved.txt\" && git -C \"{repo}\" add moved.txt && \
             git -C \"{repo}\" -c commit.gpgsign=false commit -q -m moved && git -C \"{repo}\" push -q",
            full = full.display(),
            repo = repository.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the full disk to show in the inbox", |world| {
            inbox_has(world, "The disk is full")
        })
        .await;
    world
        .wait("the merge to end", |world| {
            world.item(&item)["merging"].is_null()
        })
        .await;
    assert_eq!(world.item(&item)["state"], "merging", "it stays approved");
    assert_eq!(
        runs(&check_runs),
        2,
        "at the submission and on the merge, not on main to tell whose fault it is"
    );
    assert_no_check_failure(&world, &item);

    free_disk(&world, &full);
    world
        .wait("the work to merge", |world| {
            world.item(&item)["state"] == "done"
        })
        .await;
    assert_eq!(runs(&check_runs), 3);
    assert_eq!(world.sessions().len(), 1, "no session had to take it up");
    assert_no_check_failure(&world, &item);
    assert!(inbox(&world).is_empty(), "{:?}", inbox(&world));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_on_a_full_disk_each_time_is_told_to_the_session() {
    // The work itself fills the disk: the run frees it as it ends, so there is space each time.
    let world = World::new(ADD_HELLO).await;
    world.daemon().measure_disks_as_full(true);
    let (check, check_runs) = counted_check(&world, "roomy", "exit 1");
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Fill the disk"]);
    let session = start_session(&world, &item);
    for run in 1..=3 {
        world
            .wait(&format!("run {run}"), |_| runs(&check_runs) == run)
            .await;
        if run == 3 {
            break;
        }
        world
            .wait("the full disk to show in the inbox", |world| {
                inbox_has(world, "The disk is full")
            })
            .await;
        world.daemon().measure_disks_as_full(false);
        world
            .wf
            .add(&["--title", "Wakes the dispatcher", "--draft"]);
        world
            .wait("the disk to have space", |world| {
                !inbox_has(world, "The disk is full")
            })
            .await;
        world.daemon().measure_disks_as_full(true);
    }
    world
        .wait("the session to be told", |world| {
            world
                .wf
                .run(&["session", "watch", short(&session), "--no-follow"])
                .contains("the checks could not run: the disk was full")
        })
        .await;
    assert_eq!(runs(&check_runs), 3);
    assert_no_check_failure(&world, &item);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_fails_on_the_target_too_waits_for_the_principal() {
    let world = World::new(ADD_HELLO).await;
    world.push_file("broken.txt", "x\n", "main breaks");
    let (check, check_runs) = counted_check(&world, "unbroken", "! test -f broken.txt");
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            !comments_with(world, &item, "blocker", "`unbroken`").is_empty()
        })
        .await;
    // The blocker is written before the session ends and the item leaves the session.
    world
        .wait("the item to wait for its merge", |world| {
            world.item(&item)["state"] == "merging"
        })
        .await;
    world
        .wait("the merge to end", |world| {
            world.item(&item)["merging"].is_null()
        })
        .await;
    assert_eq!(world.item(&item)["state"], "merging");
    let blocker = &comments_with(&world, &item, "blocker", "`unbroken`")[0];
    assert!(
        blocker.starts_with("@ada The check `unbroken` fails on main itself"),
        "{blocker}"
    );
    assert!(comments_with(&world, &item, "change_request", "").is_empty());
    let waiting = inbox(&world);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0]["kind"], "blocker", "{waiting:?}");
    assert_eq!(runs(&check_runs), 2, "on the merge, then on main itself");
    assert!(!world.wf.repository.join("hello.txt").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_blocker_of_the_checks_does_not_hold_back_a_submission_told_something_meanwhile() {
    let script = "\
sh echo hi > hello.txt && git add hello.txt && git commit -q -m hello
wf work submit
turn
wf work submit
";
    let world = World::new(script).await;
    world.push_file("broken.txt", "x\n", "main breaks");
    let go = world.wf.root.path().join("go");
    let (check, check_runs) = counted_check(
        &world,
        "unbroken",
        &format!(
            "while [ ! -f \"{}\" ]; do sleep 0.1; done; ! test -f broken.txt",
            go.display()
        ),
    );
    add_checks(&world, &check);
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world
        .wait("the checks to run", |_| runs(&check_runs) == 1)
        .await;
    world.wf.run(&["comment", short(&item), "A hint"]);
    std::fs::write(&go, "").unwrap();
    let session = world.ended_session().await;
    assert_eq!(session["status"], "submitted", "{session}");
    assert_eq!(
        comments_with(&world, &item, "blocker", "`unbroken`").len(),
        1
    );
    let transcript = unwrapped(&world.transcript(&item));
    assert!(!transcript.contains("has an open blocker"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn whose_fault_a_failed_check_is_is_decided_per_check() {
    let script = "\
sh echo x > broken.txt && git add broken.txt && git commit -q -m break
wf work submit
";
    let world = World::new(script).await;
    world.push_file("main-broken.txt", "x\n", "main breaks");
    let (by_work, _) = counted_check(&world, "unbroken", "! test -f broken.txt");
    let (by_main, _) = counted_check(&world, "main-unbroken", "! test -f main-broken.txt");
    add_checks(&world, &format!("{by_work}\n{by_main}"));
    let item = world.wf.add(&["--title", "Break it"]);
    start_session(&world, &item);
    world
        .wait("the failed check", |world| {
            !comments_with(world, &item, "change_request", "").is_empty()
        })
        .await;
    world
        .wait("the session to give up", |world| {
            world.item(&item)["state"] == "open"
        })
        .await;
    let requests = comments_with(&world, &item, "change_request", "");
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert!(requests[0].contains("`unbroken`"), "{requests:?}");
    let told = comments_with(&world, &item, "comment", "`main-unbroken`");
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("fails on main itself"), "{told:?}");
    assert!(comments_with(&world, &item, "blocker", "").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_check_that_runs_too_long_is_stopped_and_waits_for_the_principal() {
    let world = World::new(ADD_HELLO).await;
    world.machine_config("[check]\nmax_timeout = \"1s\"\n");
    add_checks(
        &world,
        "[[merge.check]]\nname = \"slow\"\nrun = [\"sleep\", \"30\"]\n",
    );
    let item = world.wf.add(&["--title", "Add hello"]);
    start_session(&world, &item);
    world
        .wait("the blocker", |world| {
            !comments_with(world, &item, "blocker", "`slow`").is_empty()
                && world.item(&item)["state"] == "merging"
        })
        .await;
    let blocker = &comments_with(&world, &item, "blocker", "`slow`")[0];
    assert!(blocker.contains("ran longer than 1s"), "{blocker}");
    assert!(!world.wf.repository.join("hello.txt").exists());
}

/// `wf daemon restart` is the real stop (SIGTERM) and spawn: a daemon in the background has no
/// injected harnesses, so the fake agent stands in for `claude-agent-acp` on the daemon's PATH.
#[test]
fn a_parked_session_resumes_when_wf_daemon_restart_replaces_the_daemon() {
    let script = "\
wf comment {item} \"which crate?\" --block
turn
say got {item}
wf work submit
";
    let setup = World::without_daemon(&[]);
    let wf = &setup.wf;
    let script_path = wf.root.path().join("script-claude.txt");
    std::fs::write(&script_path, script).unwrap();
    let shim = wf.bin.join("claude-agent-acp");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nexport FAKE_AGENT_SCRIPT='{}' WF_BIN='{}' FAKE_AGENT_REOPENS=resume \
             XDG_DATA_HOME='{}' USER=ada\nexec '{}'\n",
            script_path.display(),
            env!("CARGO_BIN_EXE_wf"),
            wf.data.display(),
            fake_agent().display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let config = wf.root.path().join("config/workforce");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), SANDBOX_OFF).unwrap();

    let _guard = BackgroundDaemon(wf);
    let first = wf.json(&["daemon", "start", "--no-network"]);
    let item = wf.add(&["--title", "Waits over a daemon restart"]);
    wf.json(&["session", "start", short(&item), "--agent", "coder"]);
    let sessions = || wf.json(&["session", "list"]).as_array().unwrap().clone();
    let wait_for = |what: &str, status: &str| {
        for _ in 0..400 {
            if sessions().first().is_some_and(|s| s["status"] == status) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let log = wf.run(&["daemon", "log"]);
        panic!("timed out waiting for {what}: {:#?}\n{log}", sessions());
    };
    wait_for("the session to park", "parked");

    let second = wf.json(&["daemon", "restart", "--no-network"]);
    assert_ne!(second["pid"], first["pid"]);
    assert_eq!(sessions()[0]["status"], "parked", "parked over the restart");

    wf.run(&[
        "comment",
        short(&item),
        "Use humantime",
        "--resolve-blockers",
    ]);
    wait_for("the resumed session to submit", "submitted");
    assert_eq!(sessions().len(), 1, "the same session went on");
    let transcript = wf.run(&["session", "watch", short(&item), "--no-follow"]);
    assert!(transcript.contains("- @ada (comment "), "{transcript}");
    assert!(transcript.contains("): Use humantime"), "{transcript}");
}

#[tokio::test(flavor = "multi_thread")]
async fn work_that_stopped_merging_goes_back_to_work_before_the_principal_is_asked() {
    // The reviewer approves, which would offer the review to the principal, only after main moved
    // on and the branch conflicts with it. The second session waits to be let go.
    let coder = "\
sh if [ \"$(git log -1 --format=%s)\" != branch ]; then echo branch > file.txt && git add file.txt && git commit -q -m branch; else while [ ! -f \"$XDG_DATA_HOME/again\" ]; do sleep 0.1; done; fi
wf work submit
";
    let reviewer = "\
sh while [ ! -f \"$XDG_DATA_HOME/go\" ]; do sleep 0.1; done
wf review --approve
";
    let world = review_world(coder, reviewer).await;
    let item = world
        .wf
        .add(&["--title", "Change the file", "--review", "critical"]);
    world
        .wait("the review session", |world| {
            world
                .sessions()
                .iter()
                .any(|session| session["role"] == "review")
        })
        .await;
    world.push_file("file.txt", "main\n", "main moves on");
    std::fs::write(world.wf.data.join("go"), "").unwrap();
    world
        .wait("the change request", |world| {
            !comments_with(world, &item, "change_request", "conflicts in file.txt").is_empty()
        })
        .await;
    assert_ne!(world.item(&item)["state"], "review");
    let inbox = world.wf.run(&["inbox"]);
    assert!(!inbox.contains("review of"), "{inbox}");
    std::fs::write(world.wf.data.join("again"), "").unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_principal_review_that_stopped_merging_stays_in_the_inbox_as_stale_until_it_merges_again()
{
    let coder = "\
sh echo branch > file.txt && git add file.txt && git commit -q -m branch
wf work submit
";
    let reviewer = "wf review --approve\n";
    let world = review_world(coder, reviewer).await;
    let item = world
        .wf
        .add(&["--title", "Change the file", "--review", "critical"]);
    world
        .wait("the review in the inbox", |world| {
            world.wf.run(&["inbox"]).contains("review of")
        })
        .await;
    // The daemon's first check of the principal step must pass before main moves; a comment
    // makes it check again.
    world
        .wait("the daemon to check that the review merges", |world| {
            world.daemon().reviews_found_merging() > 0
        })
        .await;
    let repository = &world.wf.repository;
    world.push_file("file.txt", "main\n", "main moves on");
    world.wf.run(&["comment", short(&item), "main moved"]);
    world
        .wait("the stale review", |world| {
            world.wf.run(&["inbox"]).contains("Stale since")
        })
        .await;
    // The commit is the one that merged before, so only the moved head can have caused this.
    assert!(!comments_with(&world, &item, "change_request", "conflicts in file.txt").is_empty());
    assert_eq!(world.item(&item)["state"], "review");
    assert!(world.wf.run(&["inbox"]).contains("review of"));
    // The principal reverts the change: a rewind of the target would be moved forward again to
    // the tip the log names.
    git_in(repository, &["revert", "--quiet", "--no-edit", "HEAD"]);
    world.push();
    world.wf.run(&["comment", short(&item), "main moved back"]);
    world
        .wait("the stale marker to clear", |world| {
            !world.wf.run(&["inbox"]).contains("Stale since")
        })
        .await;
    assert!(world.wf.run(&["inbox"]).contains("review of"));
    assert!(!comments_with(&world, &item, "comment", "Merges into main again").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn work_whose_head_is_missing_waits_without_failing_and_starts_once_it_arrives() {
    let script = "\
sh echo wip > wip.txt && git add wip.txt && git commit -q -m wip
wf work release --note \"not yet\"
";
    let mut world = World::new(script).await;
    let item = world.wf.add(&["--title", "Carry on"]);
    start_session(&world, &item);
    world.ended_session().await;
    let branch = format!("wf/{}", &item[..12]);
    let bare = world.bare();
    let head = git_in(&bare, &["rev-parse", &branch]);

    // The head the log names leaves this repository, as if another device had named it and it
    // had not arrived yet. A copy is kept aside to bring it back.
    let aside = world.wf.root.path().join("aside.git");
    git_in(
        world.wf.root.path(),
        &["init", "--quiet", "--bare", aside.to_str().unwrap()],
    );
    git_in(
        &aside,
        &[
            "fetch",
            "--quiet",
            bare.to_str().unwrap(),
            &format!("{branch}:{branch}"),
        ],
    );
    let repositories = bare.parent().unwrap().join("repositories");
    let _ = std::fs::remove_dir_all(&repositories);
    let head_is_here = || {
        std::process::Command::new("git")
            .args(["-C", bare.to_str().unwrap(), "cat-file", "-e", &head])
            .status()
            .is_ok_and(|status| status.success())
    };
    // A refs pass that read the log while the head was still here would set the branch again,
    // as it should, so the head goes while no daemon runs.
    world.halt().await;
    git_in(
        &bare,
        &["update-ref", "-d", &format!("refs/heads/{branch}")],
    );
    git_in(&bare, &["gc", "--quiet", "--prune=now"]);
    assert!(!head_is_here(), "the head is gone");
    world.start_again().await;

    world.automate("coder", "work");
    world
        .dispatched(|world| {
            world.wf.run(&["comment", short(&item), "the head is gone"]);
        })
        .await;
    world
        .wait("status to say the head is not to be had", |world| {
            let status = world.wf(&["status"]);
            status["awaiting_commits"].as_array().is_some_and(|lines| {
                lines.iter().any(|line| {
                    line.as_str().is_some_and(|line| {
                        line.contains(&head[..7]) && line.contains("is unavailable")
                    })
                })
            })
        })
        .await;
    assert_eq!(world.sessions().len(), 1, "nothing starts without the head");

    // Once it is back, the next pass of the dispatcher starts the work on it: the wait was not
    // a failed start, which would hold the item back for minutes.
    git_in(
        &bare,
        &[
            "fetch",
            "--quiet",
            aside.to_str().unwrap(),
            &format!("{branch}:{branch}"),
        ],
    );
    world.wf.run(&["comment", short(&item), "the head is back"]);
    // The agent releases the work at once, so it may have started more than once by now.
    world
        .wait("the work to start again", |world| {
            world.sessions().len() >= 2
        })
        .await;
}

/// Starts `/bin/sleep 120` as a daemon does, by a double fork out of the session's process group
/// and session, so that `launchd` or init adopts it, and writes its pid to the file it is given.
/// macOS hides the environment of its own programs, such as `sleep`.
/// The orphan waits until the process that forked it is no longer its parent, not until pid 1 is:
/// on Linux a subreaper, such as the `systemd` of a login, may adopt it instead.
const DAEMONIZE_SLEEP: &str =
    "use POSIX; exit if fork; POSIX::setsid(); $forker = $$; exit if fork;
select undef, undef, undef, 0.01 while getppid() == $forker;
open F, '>', \"$ARGV[0].written\"; print F $$; close F; rename \"$ARGV[0].written\", $ARGV[0];
open STDIN, '<', '/dev/null'; open STDOUT, '>', '/dev/null'; open STDERR, '>', '/dev/null';
exec '/bin/sleep', '120';
";

/// The orphans a test's sessions started, by the files they wrote their pids to. Whatever runs of
/// them when the test ends is killed; one a test that is killed leaves ends by itself.
struct Orphans {
    directory: PathBuf,
}

impl Orphans {
    fn new(world: &World) -> Self {
        let directory = world.wf.root.path().join("orphans");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("daemonize.pl"), DAEMONIZE_SLEEP).unwrap();
        Self { directory }
    }

    /// The script line that orphans `sleep` named `name`, from the directory `cd` goes to, if any.
    fn line(&self, name: &str, cd: Option<&Path>) -> String {
        let start = format!(
            "perl {} {}",
            self.directory.join("daemonize.pl").display(),
            self.directory.join(format!("{name}.pid")).display()
        );
        match cd {
            Some(directory) => format!("sh cd {} && {start}\n", directory.display()),
            None => format!("sh {start}\n"),
        }
    }

    /// The pid of the orphan named `name`, once it runs.
    async fn pid(&self, world: &World, name: &str) -> i32 {
        let file = self.directory.join(format!("{name}.pid"));
        world
            .wait(&format!("{name} to run"), |_| file.is_file())
            .await;
        std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    }

    /// Waits until the orphan named `name` has ended and been reaped, and forgets it, so that the
    /// drop does not kill a process that was given its pid since.
    async fn wait_ended(&self, world: &World, name: &str) {
        let pid = self.pid(world, name).await;
        world
            .wait(&format!("{name} to be stopped"), |_| {
                // SAFETY: signal 0 only asks whether the process is there.
                unsafe { libc::kill(pid, 0) != 0 }
            })
            .await;
        std::fs::remove_file(self.directory.join(format!("{name}.pid"))).unwrap();
    }
}

impl Drop for Orphans {
    fn drop(&mut self) {
        for entry in std::fs::read_dir(&self.directory).into_iter().flatten() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|extension| extension == "pid")
                && let Ok(pid) = std::fs::read_to_string(&path).unwrap().trim().parse()
            {
                // SAFETY: a signal to a pid touches no memory of this process.
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// What the daemon logs once it has stopped what a session left running. The tests do not wait for
/// a count: a process that started an orphan may itself still be ending, and is then counted too.
const STOPPED_LEFT_RUNNING: &str = "it left running";

/// Whether `pid` runs now. Asked once what could have stopped it is done: the daemon's stop
/// returns only once what it signalled is gone, so nothing it signalled is still ending.
fn is_running(pid: i32) -> bool {
    // SAFETY: signal 0 only asks whether the process is there.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Whether the environment of `pid`, which a session started, is hidden: macOS hides that of its own
/// programs unless System Integrity Protection is off, as on the runners of GitHub.
fn hides_environment(pid: i32) -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let shown = std::process::Command::new("/bin/ps")
        .args(["-Eww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    assert!(shown.status.success(), "{shown:?}");
    !String::from_utf8_lossy(&shown.stdout).contains("WF_SESSION=")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_stops_what_it_left_running_at_its_end_and_not_a_live_sessions() {
    let mut world = World::agents(&[("coder", ""), ("keeper", "")]).await;
    let orphans = Orphans::new(&world);
    let outside = world.wf.root.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(
        &world.scripts["fake-keeper"],
        // A second hang for the resume after the restart.
        format!("{}hang\nhang\n", orphans.line("kept", None)),
    )
    .unwrap();
    std::fs::write(
        &world.scripts["fake-coder"],
        format!(
            "{}{}wf work release --note done\n",
            orphans.line("inside", None),
            orphans.line("outside", Some(&outside)),
        ),
    )
    .unwrap();
    let kept_item = world.wf.add(&["--title", "Keeps running"]);
    world
        .wf
        .run(&["session", "start", short(&kept_item), "--agent", "keeper"]);
    let kept = orphans.pid(&world, "kept").await;

    let item = world.wf.add(&["--title", "Leaves sleep running"]);
    start_session(&world, &item);
    orphans.pid(&world, "inside").await;
    let outside = orphans.pid(&world, "outside").await;
    // Asked of `kept`, which runs until the end of the test.
    let hidden = hides_environment(kept);
    world
        .wait("the session to be released", |world| {
            statuses(world)
                .iter()
                .any(|status| status.ends_with("released"))
        })
        .await;
    orphans.wait_ended(&world, "inside").await;
    world
        .wait("the daemon to say that it is done stopping", |world| {
            world.log.contains(STOPPED_LEFT_RUNNING)
        })
        .await;
    assert!(is_running(kept), "a live session keeps its orphan");
    // An orphan that shows its environment carries the session's mark wherever it runs; one that
    // hides it is the session's only where the session runs.
    if hidden {
        assert!(
            is_running(outside),
            "an orphan with a hidden environment outside the session's directory runs on"
        );
    } else {
        orphans.wait_ended(&world, "outside").await;
    }

    // A starting daemon removes stray repositories only once it has stopped what ended sessions
    // left running.
    let task_repository = PathBuf::from(world.wf.run(&["task", "path", short(&kept_item)]).trim());
    let stray = task_repository.parent().unwrap().join("stray-12345678");
    std::fs::create_dir_all(&stray).unwrap();
    world.restart().await;
    world
        .wait(
            "the restarted daemon to stop what ended sessions left",
            |_| !stray.exists(),
        )
        .await;
    assert!(is_running(kept), "a resumed session keeps its orphan");
    let live = world
        .sessions()
        .into_iter()
        .find(|session| session["status"] == "live")
        .unwrap();
    world
        .wf
        .run(&["session", "stop", short(live["id"].as_str().unwrap())]);
    orphans.wait_ended(&world, "kept").await;
    drop(world);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_starting_daemon_stops_what_a_session_that_ended_meanwhile_left_running() {
    let mut world = World::new("").await;
    let orphans = Orphans::new(&world);
    std::fs::write(
        &world.scripts["fake-coder"],
        format!("{}hang\n", orphans.line("left", None)),
    )
    .unwrap();
    let item = world.wf.add(&["--title", "Ends as the next daemon starts"]);
    start_session(&world, &item);
    let left = orphans.pid(&world, "left").await;
    world.halt().await;
    assert!(is_running(left), "a session left live keeps its orphan");
    // Without its record the next daemon cannot resume the session, and ends it as it starts.
    std::fs::remove_file(agent_session_record_path(&world.wf.data)).unwrap();
    world.start_again().await;
    world.sessions_ended(&["coder interrupted"]).await;
    orphans.wait_ended(&world, "left").await;
    world
        .wait("the daemon to say that it is done stopping", |world| {
            world.log.contains(STOPPED_LEFT_RUNNING)
        })
        .await;
}

/// A background command that runs until `release` exists, and ends by itself after half a minute
/// if it never does.
fn until_released(release: &Path) -> String {
    format!(
        "for tick in $(seq 600); do [ -e '{}' ] && exit 0; sleep 0.05; done",
        release.display()
    )
}

/// How many messages with `method` wf sent the agent of `session`.
fn sent_to_agent(world: &World, session: &str, method: &str) -> usize {
    let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
    let transcript = wf_daemon::DataDir::new(world.wf.data.join("workforce"))
        .transcript(&workforce, session.parse().unwrap());
    std::fs::read_to_string(transcript)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<wf_harness::TranscriptEntry>(line).ok())
        .filter(|entry| {
            entry.direction == wf_harness::Direction::ToAgent && entry.message["method"] == method
        })
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_that_leaves_work_in_the_background_waits_for_it_then_goes_on() {
    let release = tempfile::tempdir().unwrap();
    let release = release.path().join("release");
    let world = World::new(&format!(
        "background {}\nsay Tests started.\nturn\nsay Tests passed.\nhang\n",
        until_released(&release)
    ))
    .await;
    let item = world.wf.add(&["--title", "Tests in the background"]);
    let session = start_agent(&world, &item).await;
    world
        .wait("the daemon to wait on the background", |world| {
            world.log.contains("waiting on 1 in the background")
        })
        .await;
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 1);
    std::fs::write(&release, "").unwrap();
    world
        .wait("the agent to be prompted again", |world| {
            world.transcript(&item).contains("Tests passed.")
        })
        .await;
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn background_work_that_runs_alone_too_long_is_asked_about_then_no_longer_waited_for() {
    let release = tempfile::tempdir().unwrap();
    let release = release.path().join("release");
    let world = World::new(&format!(
        "background {}\nsay Server started.\nturn\nsay Keeping the server.\nturn\n\
         say Went on.\nturn\nsay Still going.\nhang\n",
        until_released(&release)
    ))
    .await;
    world
        .wf
        .run(&["agent", "edit", "coder", "--background-limit", "1s"]);
    let item = world.wf.add(&["--title", "A server in the background"]);
    let session = start_agent(&world, &item).await;
    // Asked about the server once; its answer keeps it, so the next turn does not wait for it.
    world
        .wait("the agent to go on past the kept server", |world| {
            world.transcript(&item).contains("Still going.")
        })
        .await;
    assert_eq!(sent_to_agent(&world, &session, "session/prompt"), 4);
    assert_eq!(world.log.count("ran alone in the background"), 1);
    assert!(
        world
            .transcript(&item)
            .contains("only your background work ran")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_session_that_waits_on_background_work_cancels_it() {
    let directory = tempfile::tempdir().unwrap();
    let pid = directory.path().join("pid");
    let world = World::new(&format!(
        "background echo $$ > '{}'; {}\nsay Tests started.\n",
        pid.display(),
        until_released(&directory.path().join("release"))
    ))
    .await;
    let item = world.wf.add(&["--title", "Stopped in the background"]);
    let session = start_agent(&world, &item).await;
    world
        .wait("the daemon to wait on the background", |world| {
            world.log.contains("waiting on 1 in the background")
                && std::fs::read_to_string(&pid).is_ok_and(|pid| pid.ends_with('\n'))
        })
        .await;
    let pid: i32 = std::fs::read_to_string(&pid)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    world.wf.run(&["session", "stop", short(&session)]);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "cancelled");
    world
        .wait("the background command to be cancelled and gone", |world| {
            sent_to_agent(world, &session, "terminal/cancel") == 1
                // SAFETY: signal 0 only asks whether the process is there.
                && unsafe { libc::kill(pid, 0) } != 0
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_v2_agent_that_reports_no_background_work_is_nudged_and_released_as_before() {
    let world = World::new("").await;
    let item = world.wf.add(&["--title", "Idle in v2"]);
    let session = start_session(&world, &item);
    let ended = world.ended_session().await;
    assert_eq!(ended["status"], "released");
    assert!(sent_to_agent(&world, &session, "session/prompt") > 1);
    assert!(world.log.contains("speaks ACP v2"));
    assert!(!world.log.contains("in the background"));
}

/// The transcript of `session` as it is on disk.
fn transcript_file(world: &World, session: &str) -> String {
    let (_, workforce) = wf_cli::workspace::require_workforce(&world.wf.repository).unwrap();
    let path = wf_daemon::DataDir::new(world.wf.data.join("workforce"))
        .transcript(&workforce, session.parse().unwrap());
    std::fs::read_to_string(path).unwrap()
}

/// What the machine config of the scrubbing tests gives agents: a key that is made up, and a value
/// that is no secret.
const KEYS: &str = "\
[environment]
set = { DEPLOY_KEY = 'no-real-key-0001', CACHE_NAME = 'shared-cache-0001' }
not_secret = ['CACHE_NAME']

[scrub]
exceptions = ['desk@lovelace\\.dev']

[[scrub.pattern]]
kind = 'customer'
regex = 'CUST-[0-9]+'
";

#[tokio::test(flavor = "multi_thread")]
async fn keys_and_personal_data_are_scrubbed_from_the_transcript_and_what_an_agent_writes() {
    let world = World::new(
        "\
say $DEPLOY_KEY is no-real-key-0001, $CACHE_NAME is shared-cache-0001.
tool curl -H 'X-Key: no-real-key-0001' for CUST-17
sh echo no-real-key-0001 > key.txt && git add key.txt && git commit --quiet -m Key
wf comment {item} \"Ask ann@lovelace.dev or desk@lovelace.dev about no-real-key-0001\"
wf task add --draft --title \"Call ann@lovelace.dev\"
usage 100 20 0.25
wf work submit --note \"Works with bm8tcmVhbC1rZXktMDAwMQ==\"
",
    )
    .await;
    world.machine_config(KEYS);
    let item = world.wf.add(&["--title", "Use the key"]);
    world
        .wf
        .run(&["comment", short(&item), "Mail ann@lovelace.dev when done"]);
    let session = start_session(&world, &item);
    world.ended_session().await;
    world
        .wait("the count of the session", |world| {
            logged_events(world)
                .iter()
                .any(|event| matches!(event.content.body, EventBody::SessionUsage(_)))
        })
        .await;

    let file = transcript_file(&world, &session);
    for secret in ["no-real-key-0001", "bm8tcmVhbC1rZXktMDAwMQ", "CUST-17"] {
        assert!(!file.contains(secret), "{secret} in {file}");
    }
    let shown = world.transcript(&item);
    for text in [
        "$DEPLOY_KEY is [DEPLOY_KEY], $CACHE_NAME is shared-cache-0001.",
        "[CUSTOMER]",
    ] {
        assert!(shown.contains(text), "{text} in {shown}");
    }

    let texts: Vec<String> = logged_events(&world)
        .into_iter()
        .filter_map(|event| {
            if let EventBody::Commented(comment) = event.content.body {
                Some(comment.text)
            } else if let EventBody::TaskCreated(created) = event.content.body {
                Some(created.title)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        texts,
        [
            "Use the key",
            "Mail ann@lovelace.dev when done",
            "Ask [EMAIL] or desk@lovelace.dev about \
             [DEPLOY_KEY]",
            "Call [EMAIL]",
            "Works with [DEPLOY_KEY]",
        ]
    );

    // The work is the code, and stays.
    world
        .wait("the merge", |world| world.item(&item)["state"] == "done")
        .await;
    let diff = world.wf.run(&["task", "diff", short(&item)]);
    assert!(diff.contains("+no-real-key-0001"), "{diff}");

    // What was scrubbed from the log is counted beside what was from the transcript.
    let from_log: Vec<Value> = file
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["message"]["wrote"].is_string())
        .map(|line| line["scrubbed"].clone())
        .collect();
    assert_eq!(
        from_log,
        [
            serde_json::json!({"EMAIL": 1, "DEPLOY_KEY": 1}),
            serde_json::json!({"EMAIL": 1}),
            serde_json::json!({"DEPLOY_KEY": 1}),
        ]
    );
    let detail = world.wf(&["session", "show", &session]);
    let count = |kind: &str| detail["scrubbed"][kind].as_u64().unwrap();
    assert_eq!(count("CUSTOMER"), 1, "{detail}");
    assert!(count("DEPLOY_KEY") > 2, "{detail}");
    assert!(count("EMAIL") > 2, "{detail}");
    let printed = world.wf.run(&["session", "show", &session]);
    assert!(printed.contains("1 × CUSTOMER"), "{printed}");
    assert!(!printed.contains("no-real-key"), "{printed}");

    let usage = &world.item(&item)["stats"]["usage"];
    assert_eq!(usage["tool_calls"], 1, "{usage}");
    assert_eq!(usage["cost"]["USD"], 250_000, "{usage}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_session_goes_on_in_a_scrubbed_transcript() {
    let mut world = World::new(
        "say One no-real-key-0001.\nhang\nturn\nsay Two no-real-key-0001.\nwf work release --note done\n",
    )
    .await;
    world.machine_config(KEYS);
    let item = world.wf.add(&["--title", "Go on"]);
    let session = start_agent(&world, &item).await;
    world
        .wait("the first prompt", |world| {
            sent_to_agent(world, &session, "session/prompt") == 1
        })
        .await;
    world.restart().await;
    let ended = world.ended_session().await;
    assert_eq!(ended["id"], session.as_str());
    let shown = world.transcript(&item);
    for text in ["One [DEPLOY_KEY].", "Two [DEPLOY_KEY]."] {
        assert!(shown.contains(text), "{text} in {shown}");
    }
    assert!(!transcript_file(&world, &session).contains("no-real-key"));
}
