//! What the tests that run the `wf` binary share.

#![allow(dead_code)]

pub mod store;
pub mod terminal;

use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use wf_core::event::{Event, EventBody};
use wf_core::identity::{Actor, DeviceSigner, PrincipalSigner};
use wf_store::{RedbStore, Replica};

pub struct Sandbox {
    pub root: TempDir,
    pub repository: PathBuf,
    pub data: PathBuf,
    pub bin: PathBuf,
}

/// A session's own identity, which `cargo test` inherits inside a session, must not reach the
/// sandboxed workforce: `Workspace::open` in the test process reads it as well as `wf` does. Nor
/// may the machine's runtime directory, where `Workspace::open` would find the machine's daemon;
/// every `wf` the sandbox runs is given a runtime directory of its own.
fn clear_session_identity() {
    static CLEARED: std::sync::Once = std::sync::Once::new();
    CLEARED.call_once(|| {
        for variable in [
            "WF_SESSION",
            "WF_SESSION_TOKEN",
            "WF_WORKFORCE",
            "WF_DATA_DIR",
            "WF_DAEMON_SOCKET",
            "XDG_RUNTIME_DIR",
        ] {
            // SAFETY: runs once, before the test that called it spawns or reads anything.
            unsafe { std::env::remove_var(variable) };
        }
    });
}

impl Sandbox {
    pub fn new() -> Self {
        Self::in_root(TempDir::new().unwrap())
    }

    /// Outside the temporary files of the system, which every sandbox lets agents write.
    pub fn outside_temporary_files() -> Self {
        Self::in_root(TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap())
    }

    fn in_root(root: TempDir) -> Self {
        clear_session_identity();
        wf_vcs::testing::ignore_machine_config();
        let repository = root.path().join("repo");
        let data = root.path().join("data");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&repository).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        for harness in ["claude-agent-acp", "opencode"] {
            let path = bin.join(harness);
            std::fs::write(&path, "#!/bin/sh\n").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Commands that show or check out work run git.
        let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|directory| directory.join("git"))
            .find(|path| path.is_file())
            .expect("git is installed");
        std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
        Self {
            root,
            repository,
            data,
            bin,
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wf"));
        command
            .args(args)
            .current_dir(&self.repository)
            .env("XDG_DATA_HOME", &self.data)
            .env("XDG_RUNTIME_DIR", self.root.path().join("run"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("PATH", &self.bin)
            .env("USER", "ada")
            // A session's own identity must not leak into the sandboxed workforce.
            .env_remove("WF_SESSION")
            .env_remove("WF_SESSION_TOKEN")
            .env_remove("WF_WORKFORCE")
            .env_remove("WF_DATA_DIR");
        inherit_only_stdio(&mut command);
        command
    }

    pub fn run(&self, args: &[&str]) -> String {
        let output = output(&mut self.command(args));
        assert!(
            output.status.success(),
            "wf {args:?} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn fail(&self, args: &[&str]) -> String {
        let output = output(&mut self.command(args));
        assert!(!output.status.success(), "wf {args:?} should fail");
        String::from_utf8(output.stderr).unwrap()
    }

    pub fn json(&self, args: &[&str]) -> Value {
        let mut all = args.to_vec();
        all.push("--json");
        let value: Value = serde_json::from_str(&self.run(&all)).unwrap();
        assert_eq!(value["schema"], wf_cli::view::SCHEMA_VERSION);
        value["data"].clone()
    }

    /// Adds a task that can be worked on at once, unless `args` say `--draft`.
    pub fn add(&self, args: &[&str]) -> String {
        let mut all = vec!["task", "add"];
        all.extend_from_slice(args);
        if !args.contains(&"--draft") {
            all.push("--open");
        }
        self.json(&all)["id"].as_str().unwrap().to_string()
    }

    /// Writes `body` straight into the store, as the daemon would.
    pub fn author(&self, body: EventBody) -> Event {
        let id = self.json(&["status"])["id"].as_str().unwrap().to_string();
        let data = self.data.join("workforce");
        let directory = data.join(&id);
        let principal =
            PrincipalSigner::from_bytes(&read_key(&directory.join("principal.key"))).unwrap();
        let device = DeviceSigner::from_bytes(&read_key(&data.join("keys/device.key"))).unwrap();
        let store = RedbStore::open(directory.join("store.redb")).unwrap();
        Replica::open(store, id.parse().unwrap())
            .unwrap()
            .author(
                &device,
                Actor::Daemon(principal.key()),
                wf_store::now_ms(),
                body,
            )
            .unwrap()
    }
}

fn read_key(path: &Path) -> [u8; 32] {
    let text = std::fs::read_to_string(path).unwrap();
    let bytes = data_encoding::HEXLOWER
        .decode(text.trim().as_bytes())
        .unwrap();
    bytes.try_into().unwrap()
}

/// Has `command` inherit no descriptor beyond stdin, stdout and stderr. The tests spawn from many
/// threads at once, and on macOS std sets close-on-exec on a new pipe in a second step: a `wf`
/// spawned in between inherits the write end of another command's output, and one that lives
/// long, as a daemon in the background does, keeps that command's output from ending.
pub fn inherit_only_stdio(command: &mut Command) {
    // SAFETY: setting close-on-exec only calls functions that are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            close_fds::set_fds_cloexec(3, &[]);
            Ok(())
        });
    }
}

/// How long a command a test runs may take before the test fails instead of waiting on.
const COMMAND_LIMIT: Duration = Duration::from_secs(120);

thread_local! {
    /// How long each command may take in the [`poll`] this thread is in, if it is in one.
    static POLL_LIMIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// A command that was stopped because it took longer than it may.
#[derive(Debug)]
pub struct Unfinished {
    ran: String,
    limit: Duration,
}

impl std::fmt::Display for Unfinished {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} did not finish within {:?}",
            self.ran, self.limit
        )
    }
}

/// Runs `poll`, in which each command run with [`output`], as [`Sandbox::run`] does, may take
/// `limit`. The first that takes longer ends the poll and is returned, for the wait that polls to
/// try again; any other failure in `poll` fails the test as it does elsewhere.
pub fn poll<T>(limit: Duration, poll: impl FnOnce() -> T) -> Result<T, Unfinished> {
    let outside = POLL_LIMIT.replace(Some(limit));
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(poll));
    POLL_LIMIT.set(outside);
    outcome.map_err(|failure| match failure.downcast::<Unfinished>() {
        Ok(unfinished) => *unfinished,
        Err(failure) => std::panic::resume_unwind(failure),
    })
}

/// Runs `command` to the end and reads its output, as `Command::output` does, but fails the test
/// with what it ran once that takes longer than `COMMAND_LIMIT`; in a [`poll`], it ends the poll
/// once it takes longer than the poll allows. Output does not end while another process holds a
/// descriptor of it, even after the command exited.
pub fn output(command: &mut Command) -> Output {
    match POLL_LIMIT.get() {
        None => output_within(command, COMMAND_LIMIT),
        // Unwinds to `poll` without the message of a panic, as the test has not failed.
        Some(limit) => finish_within(command, limit)
            .unwrap_or_else(|unfinished| std::panic::resume_unwind(Box::new(unfinished))),
    }
}

/// [`output`], with the time it may take.
pub fn output_within(command: &mut Command, limit: Duration) -> Output {
    finish_within(command, limit).unwrap_or_else(|unfinished| panic!("{unfinished}"))
}

/// [`output_within`], for a caller that goes on when the command takes longer than `limit`. The
/// command and what it started are killed then.
pub fn finish_within(command: &mut Command, limit: Duration) -> Result<Output, Unfinished> {
    let ran = format!("{command:?}");
    let child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("{ran} does not start: {error}"));
    finish(child, &ran, limit)
}

/// Waits for `child`, which runs `ran` and leads a process group of its own, to end and reads its
/// output, as `Child::wait_with_output` does; one that takes longer than `limit` is killed with
/// its group and fails the test.
pub fn output_of(child: std::process::Child, ran: &str, limit: Duration) -> Output {
    finish(child, ran, limit).unwrap_or_else(|unfinished| panic!("{unfinished}"))
}

fn finish(child: std::process::Child, ran: &str, limit: Duration) -> Result<Output, Unfinished> {
    let group = child.id() as libc::pid_t;
    let (finished, outcome) = mpsc::channel();
    std::thread::spawn(move || finished.send(child.wait_with_output()));
    match outcome.recv_timeout(limit) {
        Ok(output) => Ok(output.unwrap_or_else(|error| panic!("{ran} failed: {error}"))),
        Err(_) => {
            // SAFETY: only sends a signal, to the group of a child that was not waited for yet.
            unsafe { libc::killpg(group, libc::SIGKILL) };
            Err(Unfinished {
                ran: ran.to_string(),
                limit,
            })
        }
    }
}

/// The fake agent, an example of this package. Examples are built next to `wf`, in
/// `<target>/<profile>/examples`, wherever cargo keeps the test binaries.
///
/// `cargo test --test <name>` does not build examples, so the binary may be missing or from
/// before the last change. It must print the source this test was built with, or the test fails
/// at once with the command that builds it. Cargo cannot build it from here: it holds the lock on
/// the target directory while the tests run.
pub fn fake_agent() -> PathBuf {
    static CHECKED: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    CHECKED
        .get_or_init(|| {
            let wf = std::path::Path::new(env!("CARGO_BIN_EXE_wf"));
            let path = wf.with_file_name("examples").join("fake-acp-agent");
            let profile = match wf.parent().and_then(|directory| directory.file_name()) {
                Some(name) if name != "debug" => format!(" --profile {}", name.to_string_lossy()),
                _ => String::new(),
            };
            let build = format!("cargo build -p wf-cli --example fake-acp-agent{profile}");
            let printed = Command::new(&path).arg("--source").output();
            match printed {
                Ok(printed) if printed.stdout == FAKE_AGENT_SOURCE.as_bytes() => path,
                Ok(_) => panic!("{} is outdated, run `{build}`", path.display()),
                Err(error) => panic!("{} cannot run ({error}), run `{build}`", path.display()),
            }
        })
        .clone()
}

/// The source of the fake agent, which an up to date binary prints.
const FAKE_AGENT_SOURCE: &str = include_str!("../../../wf-harness/src/bin/fake-acp-agent.rs");

pub fn short(id: &str) -> &str {
    &id[..6]
}

/// The comments in the activity of an item `wf task show --json` printed, oldest first: comments
/// of their own and the reasons given with moves and verdicts, each with the text of its entry.
pub fn comments(shown: &Value) -> Value {
    Value::Array(
        shown["activity"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["comment"].is_object())
            .map(|entry| {
                let mut comment = entry["comment"].clone();
                comment["text"] = entry["text"].clone();
                comment
            })
            .collect(),
    )
}

/// What a daemon of a test logged, across restarts, so that a wait that times out tells what the
/// daemon was doing.
#[derive(Clone, Default)]
pub struct DaemonLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

/// What [`DaemonLog`] keeps: what `wf daemon start` logs, what the dispatcher does, when it
/// catches up with the other devices, how each session's harness gets on, and which leftover
/// processes are stopped.
const LOG_FILTER: &str = "warn,wf_daemon=info,wf_daemon::peers=debug,wf_daemon::processes=debug,wf_daemon::runner::dispatch=debug,wf_daemon::runner::drive=debug,wf_daemon::runner::resume=debug,wf_net=info";
/// How many lines of the daemon log a wait that times out prints.
pub const LOG_TAIL: usize = 60;

impl DaemonLog {
    /// Where a daemon of the test logs: each daemon of the tests runs with a log of its own,
    /// which its tasks inherit.
    pub fn dispatch(&self) -> tracing::Dispatch {
        let log = self.clone();
        tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(LOG_FILTER))
            .with_ansi(false)
            .with_writer(move || log.clone())
            .finish()
            .into()
    }

    /// Whether any of it holds `text`.
    pub fn contains(&self, text: &str) -> bool {
        String::from_utf8_lossy(&self.0.lock().unwrap()).contains(text)
    }

    /// How often it holds `text`.
    pub fn count(&self, text: &str) -> usize {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .matches(text)
            .count()
    }

    /// How many bytes it holds, for [`DaemonLog::after`].
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    /// What was logged after its first `offset` bytes.
    pub fn after(&self, offset: usize) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()[offset..]).into_owned()
    }

    /// The last `lines` lines.
    pub fn tail(&self, lines: usize) -> String {
        let text = String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned();
        let all: Vec<&str> = text.lines().collect();
        all[all.len().saturating_sub(lines)..].join("\n")
    }
}

impl std::io::Write for DaemonLog {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Makes wf's bare repository of `workforce` under `data_dir` as a daemon does, with the `main` of
/// `repository`, for a daemon that is yet to start there: one that made it itself could dispatch a
/// session before the test fetched `main` into it, and the session would fail without it.
pub fn bare_repository_with_main(
    data_dir: &wf_daemon::DataDir,
    workforce: wf_core::id::WorkforceId,
    repository: &wf_vcs::testing::TestRepository,
) {
    let bare = wf_vcs::bare_repository(&data_dir.workforce(&workforce));
    wf_vcs::GitCli::create_bare_repository(&bare, "main", None, wf_vcs::Upstream::Wf).unwrap();
    wf_vcs::testing::set_identity(&bare);
    let source = repository.directory().display().to_string();
    wf_vcs::testing::git_in(
        &bare,
        &["fetch", "--quiet", &source, "main:refs/heads/main"],
    );
}

/// How long the runtime of a test may take to stop once the test is over.
const RUNTIME_STOP_LIMIT: Duration = Duration::from_secs(30);

/// Runs `test` on a multi-threaded runtime, as daemons serve on it while the test waits on them,
/// and fails when something still blocks one of its threads after the test, passed or failed.
/// `#[tokio::test]` waits for such a thread forever, and so hides the failure of the test as well.
pub fn on_runtime(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(test)));
    let stopping = std::time::Instant::now();
    runtime.shutdown_timeout(RUNTIME_STOP_LIMIT);
    let stuck = (stopping.elapsed() >= RUNTIME_STOP_LIMIT).then(|| {
        format!(
            "a blocking call still runs {}s after the test; the processes this one started:\n{}",
            RUNTIME_STOP_LIMIT.as_secs(),
            child_processes()
        )
    });
    match (outcome, stuck) {
        (Ok(()), None) => {}
        (Ok(()), Some(stuck)) => panic!("{stuck}"),
        (Err(failure), stuck) => {
            if let Some(stuck) = stuck {
                eprintln!("{stuck}");
            }
            std::panic::resume_unwind(failure)
        }
    }
}

/// The processes this one started that still run, one per line.
fn child_processes() -> String {
    let own = std::process::id().to_string();
    let listed = output_within(
        Command::new("ps").args(["-axo", "ppid=,pid=,etime=,command="]),
        Duration::from_secs(10),
    );
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.split_whitespace().next() == Some(own.as_str()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Waits until a daemon serves on `socket`, for up to five seconds.
pub async fn serving(socket: &std::path::Path) {
    for _ in 0..200 {
        if std::os::unix::net::UnixStream::connect(socket).is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the daemon does not serve on {}", socket.display());
}

/// A child process that is killed once this drops, also when the test that started it fails:
/// for one that does not end by itself, such as `wf log --follow`.
pub struct KillOnDrop(pub std::process::Child);

impl std::ops::Deref for KillOnDrop {
    type Target = std::process::Child;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Stops a daemon started with `wf daemon start`, also when the test fails.
pub struct BackgroundDaemon<'a>(pub &'a Sandbox);

impl Drop for BackgroundDaemon<'_> {
    fn drop(&mut self) {
        let _ = self.0.command(&["daemon", "stop"]).output();
    }
}

/// A stand-in for a sandbox: what agents must not reach is not there for what it runs. Only for
/// the probe, whose arguments name it, and which does not try the internet through it. `$1` stays
/// free for what a test adds.
pub const HOLDING_SANDBOX: &str = r#"for word do
  shift
  case "$word" in
    */keys/* | */outside | */other.sock) word=/nonexistent/denied ;;
    --internet) continue ;;
  esac
  set -- "$@" "$word"
done
"#;

/// Writes a stand-in for nono to `directory`: it says its version, and what it is to run it hands to
/// the shell script `text`, with the profile it got in `$profile`. That stays in the environment as
/// `FAKE_NONO_PROFILE`, for agents that look at it.
pub fn write_nono(directory: &std::path::Path, text: &str) {
    let script = format!(
        r#"if [ "$1" = --version ]; then echo "nono 0.84.0"; exit; fi
while [ "$1" != -- ]; do
  [ "$1" != --profile ] || profile=$2
  shift
done
shift
export FAKE_NONO_PROFILE="$profile"
{text}"#
    );
    // In one step, as the daemon may run it at any time.
    let staged = directory.join("nono.staged");
    write_script(&staged, &script);
    std::fs::rename(staged, directory.join("nono")).unwrap();
}

/// Writes the shell script `text` at `path`.
pub fn write_script(path: &std::path::Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{text}")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
