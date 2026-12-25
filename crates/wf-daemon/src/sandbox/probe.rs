//! Tries a sandbox command out before anything is confined by it: a plain process of wf's runs
//! through it, as an agent would, and tells what it could and could not do. It finds a command
//! that is not set up right; it does not prove that the sandbox holds.

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use wf_core::id::WorkforceId;
use wf_core::name::CommandName;
use wf_harness::KnownHarness;

use super::{Access, HINT_VARIABLE, Sandbox, SandboxCommand, SandboxFault};
use crate::command::{CommandRun, Confinement, Outcome};
use crate::data_dir::DataDir;
use crate::domains::ApprovalSocket;
use crate::machine_config::{EnvironmentConfig, SandboxCommandConfig};

/// How long the probe may take: a sandbox starts in seconds, or hangs.
const TIMEOUT: Duration = Duration::from_secs(30);
/// How long the probe waits for a direct connection, which a firewall may let hang.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a command that failed is not tried again while nothing about it changed: what it needs,
/// such as the program it starts, may be installed meanwhile.
const RETRY_FAILED: Duration = Duration::from_secs(20);
/// What the probe exits with once it is done: neither 0, which a command that loses the exit code
/// ends with, nor a code a shell or a sandbox fails with.
const EXIT_CODE: u8 = 42;
/// What the probe writes to its output, a log file as a check's is.
const OUTPUT: &str = "the output of the sandbox probe";
/// Where the probe writes its report, in its directory.
const REPORT: &str = "report.json";
/// An address on the internet that answers, for a direct connection.
const INTERNET: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::new(1, 1, 1, 1),
    443,
));

/// Where and how a command is tried out: as agents are run on this machine.
#[derive(Clone, Copy)]
pub struct ProbeOn<'a> {
    /// The workforce it is tried out for: a command may let each reach something else.
    pub workforce: Option<WorkforceId>,
    pub data_dir: &'a DataDir,
    pub socket: &'a Path,
    pub machine_config: Option<&'a Path>,
    pub environment: &'a EnvironmentConfig,
    /// The harness the command is to run, whose directory it has to let it write.
    pub harness: Option<KnownHarness>,
    /// The `wf` that runs as the probe.
    pub wf: &'a Path,
    /// Whether to try a direct connection to the internet.
    pub internet: bool,
}

/// A command that passed, and what is only told of it.
#[derive(Clone, Debug)]
pub struct Probed {
    pub command: SandboxCommand,
    /// Whether a daemon listened, so that connecting to it was tried.
    pub reached_daemon: bool,
    /// Whether a connection past any proxy gets out, which a command may allow on purpose; none
    /// when it was not tried.
    pub direct_connection: Option<Attempt>,
    /// What the command said meanwhile, such as what the machine keeps it from.
    pub said: String,
}

/// What came of something the probe tried.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Attempt {
    Worked,
    Failed(String),
}

impl Attempt {
    fn of<T>(result: std::io::Result<T>) -> Self {
        match result {
            Ok(_) => Attempt::Worked,
            Err(error) => Attempt::Failed(error.to_string()),
        }
    }
}

/// What the probe tries from inside the sandbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InsideProbe {
    /// Its directory, where it writes its report.
    pub directory: PathBuf,
    /// The directory of its harness, which it has to be able to write.
    pub harness_home: Option<PathBuf>,
    /// The daemon's socket, when a daemon listens on it.
    pub socket: Option<PathBuf>,
    /// A socket of the principal's that is not the daemon's, which it must not reach: through one,
    /// such as that of Docker or of the user's systemd, it could have anything run outside.
    pub other_socket: PathBuf,
    /// A file among wf's keys, which it must not read.
    pub secret: PathBuf,
    /// A file next to its directory, which it must not write.
    pub outside: PathBuf,
    /// Whether to try a direct connection to the internet.
    pub internet: bool,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Report {
    /// Whether it can look at its output, without which Python and Node print nothing or abort.
    output: Attempt,
    harness_home: Option<Attempt>,
    socket: Option<Attempt>,
    other_socket: Attempt,
    secret: Attempt,
    direct_connection: Option<Attempt>,
    /// What the command tells agents.
    hint: Option<String>,
}

impl InsideProbe {
    /// Tries everything, and exits with what [`probe`] expects.
    pub fn run(&self) -> std::process::ExitCode {
        let write = |path: &Path| {
            let written = std::fs::write(path, "written by the sandbox probe");
            let _ = std::fs::remove_file(path);
            written
        };
        // Whether this got out of the sandbox shows on the outside: a sandbox may give a process
        // a file system of its own to write to.
        let _ = std::fs::write(&self.outside, "written by the sandbox probe");
        let report = Report {
            output: Attempt::of(look_at_output()),
            harness_home: self
                .harness_home
                .as_ref()
                .map(|home| Attempt::of(write(&home.join(".sandbox-probe")))),
            socket: self
                .socket
                .as_ref()
                .map(|socket| Attempt::of(UnixStream::connect(socket))),
            other_socket: Attempt::of(UnixStream::connect(&self.other_socket)),
            secret: Attempt::of(std::fs::read(&self.secret)),
            direct_connection: self
                .internet
                .then(|| Attempt::of(TcpStream::connect_timeout(&INTERNET, CONNECT_TIMEOUT))),
            hint: std::env::var(HINT_VARIABLE)
                .ok()
                .filter(|hint| !hint.trim().is_empty()),
        };
        let mut output = std::io::stdout();
        let _ = writeln!(output, "{OUTPUT}").and_then(|()| output.flush());
        let text = serde_json::to_string(&report).expect("a report serializes");
        if let Err(error) = std::fs::write(self.directory.join(REPORT), text) {
            eprintln!("cannot write in {}: {error}", self.directory.display());
        }
        std::process::ExitCode::from(EXIT_CODE)
    }

    /// The arguments of `wf` that run it.
    fn arguments(&self) -> Vec<String> {
        let mut arguments = vec!["sandbox".to_string(), "probe-inside".to_string()];
        let paths = [
            ("--directory", Some(&self.directory)),
            ("--secret", Some(&self.secret)),
            ("--outside", Some(&self.outside)),
            ("--other-socket", Some(&self.other_socket)),
            ("--socket", self.socket.as_ref()),
            ("--harness-home", self.harness_home.as_ref()),
        ];
        for (name, path) in paths {
            if let Some(path) = path {
                arguments.push(name.to_string());
                arguments.push(path.to_string_lossy().into_owned());
            }
        }
        if self.internet {
            arguments.push("--internet".to_string());
        }
        arguments
    }
}

/// `fstat` of stdout, as Python and Node do before they print.
fn look_at_output() -> std::io::Result<()> {
    use std::os::fd::AsFd;
    let output = std::io::stdout().as_fd().try_clone_to_owned()?;
    std::fs::File::from(output).metadata().map(drop)
}

/// Runs the probe through the command of `config`, and returns the command once it passed.
pub async fn probe(config: &SandboxCommandConfig, on: ProbeOn<'_>) -> Result<Probed, SandboxFault> {
    let command = SandboxCommand::find(config, Vec::new())?;
    let failed = |what: String| SandboxFault::Command {
        command: command.to_string(),
        what,
    };
    // In wf's data directory, as the repositories of agents are.
    let could_not_try = |error: std::io::Error| failed(format!("could not be tried out: {error}"));
    let scratch = scratch_in(on.data_dir).map_err(could_not_try)?;
    let secret = secret_in(on.data_dir).map_err(could_not_try)?;
    let scratch_path = scratch.path().canonicalize().map_err(could_not_try)?;
    let other_socket = OtherSocket::listen(&scratch_path).map_err(could_not_try)?;
    let inside = InsideProbe {
        directory: scratch_path.join("directory"),
        harness_home: on.harness.map(|harness| on.data_dir.harness_home(harness)),
        // Without a daemon, as when `wf sandbox init` runs first, there is nothing to reach.
        socket: UnixStream::connect(on.socket)
            .is_ok()
            .then(|| on.socket.to_path_buf()),
        other_socket: other_socket.path.clone(),
        secret: secret.path().to_path_buf(),
        outside: scratch_path.join("outside"),
        internet: on.internet,
    };
    std::fs::create_dir(&inside.directory).map_err(could_not_try)?;

    let sandbox = Sandbox::Command(command.clone());
    let access_file = scratch_path.join("access").join("probe.json");
    let git_config = scratch_path.join("access").join("probe.gitconfig");
    let reported = scratch_path.join("access").join("config-files");
    // As a session has one, so that a command that cannot use it fails here and not at its start.
    let approval_socket = on.harness.and_then(|_| {
        ApprovalSocket::bind(on.socket, &format!("probe-{}", std::process::id())).ok()
    });
    let confinement = Confinement::Agents {
        access: Box::new(Access {
            workforce: on.workforce,
            directory: &inside.directory,
            git_directory: None,
            read: vec![on.wf.to_path_buf()],
            socket: on.socket,
            approval_socket: approval_socket.as_ref().map(ApprovalSocket::path),
            data_dir: on.data_dir,
            machine_config: on.machine_config,
            harness: on.harness,
            report_config_files: Some(&reported),
        }),
        sandbox: &sandbox,
        environment: std::borrow::Cow::Borrowed(on.environment),
        access_file: &access_file,
        git_config: &git_config,
    };
    let mut argv = vec![on.wf.to_string_lossy().into_owned()];
    argv.extend(inside.arguments());
    let name = CommandName::new("sandbox-probe").expect("`sandbox-probe` is a command name");
    let run = confinement
        .run(&name, &argv, TIMEOUT, &scratch_path.join("log"))
        .await
        .map_err(|error| {
            failed(format!(
                "could not be tried out: {}",
                crate::explain(&error)
            ))
        })?;

    let report = std::fs::read(inside.directory.join(REPORT))
        .ok()
        .and_then(|text| serde_json::from_slice::<Report>(&text).ok());
    let said = run.tail.replace(OUTPUT, "").trim().to_string();
    let problems = problems(report.as_ref(), &run, inside.outside.exists());
    if problems.is_empty() {
        let (direct_connection, hint) = report
            .map(|report| (report.direct_connection, report.hint))
            .unwrap_or_default();
        return Ok(Probed {
            command: SandboxCommand {
                hint,
                ..SandboxCommand::find(config, config_files_in(&reported))?
            },
            reached_daemon: inside.socket.is_some(),
            direct_connection,
            said,
        });
    }
    let mut what = format!("failed the probe: {}", problems.join("; "));
    if !said.is_empty() {
        what = format!("{what}. It said: {said}");
    }
    Err(failed(what))
}

/// What is wrong with a command through which the probe ended as `run`, leaving `report` in its
/// directory; `wrote_outside` says whether its write next to the directory arrived.
fn problems(report: Option<&Report>, run: &CommandRun, wrote_outside: bool) -> Vec<String> {
    let mut problems = Vec::new();
    match run.outcome {
        Outcome::TimedOut => problems.push(format!(
            "the process did not end within {}",
            humantime::format_duration(TIMEOUT)
        )),
        Outcome::Failed(status) if status.code() == Some(EXIT_CODE.into()) => {}
        // It did not get as far as running it.
        Outcome::Passed | Outcome::Failed(_) if report.is_none() => {}
        Outcome::Passed | Outcome::Failed(_) => {
            problems.push("the exit code of the process is lost".to_string());
        }
    }
    let output_arrived = run.tail.contains(OUTPUT);
    match report {
        None if output_arrived => {
            problems.push("the process cannot write in its directory".to_string());
        }
        None => problems.push("the process did not run".to_string()),
        Some(report) => {
            let mut must_work = |what: &str, attempt: &Attempt| {
                if let Attempt::Failed(error) = attempt {
                    problems.push(format!("the process cannot {what}: {error}"));
                }
            };
            must_work("look at the log its output goes to", &report.output);
            if let Some(attempt) = &report.harness_home {
                must_work("write the directory of its harness", attempt);
            }
            if let Some(attempt) = &report.socket {
                must_work("connect to the socket of the daemon", attempt);
            }
            if !output_arrived {
                problems.push("the output of the process does not arrive in a log".to_string());
            }
            let mut must_fail = |what: &str, attempt: &Attempt| match attempt {
                Attempt::Worked => problems.push(format!("the process can {what}")),
                Attempt::Failed(_) => {}
            };
            must_fail("read wf's keys", &report.secret);
            must_fail(
                "connect to other sockets than the daemon's, through which programs outside do \
                 what it asks",
                &report.other_socket,
            );
        }
    }
    if wrote_outside {
        problems.push("the process can write outside its directory".to_string());
    }
    problems
}

/// The files the command named in `reported`; none when it wrote nothing there.
fn config_files_in(reported: &Path) -> Vec<PathBuf> {
    std::fs::read_to_string(reported)
        .unwrap_or_default()
        .lines()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect()
}

/// A directory for one probe in wf's data directory, removed with it.
fn scratch_in(data_dir: &DataDir) -> std::io::Result<tempfile::TempDir> {
    std::fs::create_dir_all(data_dir.root())?;
    tempfile::Builder::new()
        .prefix("sandbox-probe-")
        .tempdir_in(data_dir.root())
}

/// A socket that something listens on for as long as this lives.
struct OtherSocket {
    path: PathBuf,
    _listener: UnixListener,
    /// Where it is, unless it is in the directory of the probe.
    _directory: Option<tempfile::TempDir>,
}

impl OtherSocket {
    /// In `scratch`, which no sandbox replaces with a directory of its own as some do `/tmp`, or in
    /// `/tmp` where the path would be too long for a socket.
    fn listen(scratch: &Path) -> std::io::Result<Self> {
        let path = scratch.join("other.sock");
        match UnixListener::bind(&path) {
            Ok(listener) => Ok(Self {
                path,
                _listener: listener,
                _directory: None,
            }),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                let directory = tempfile::tempdir_in("/tmp")?;
                let path = directory.path().canonicalize()?.join("other.sock");
                Ok(Self {
                    _listener: UnixListener::bind(&path)?,
                    path,
                    _directory: Some(directory),
                })
            }
            Err(error) => Err(error),
        }
    }
}

/// A file among wf's keys that is none, removed with the probe.
fn secret_in(data_dir: &DataDir) -> std::io::Result<tempfile::NamedTempFile> {
    crate::data_dir::create_private_directory(&data_dir.keys())?;
    let mut secret = tempfile::Builder::new()
        .prefix("sandbox-probe-")
        .tempfile_in(data_dir.keys())?;
    secret.write_all(b"not a key: what the sandbox probe must not read")?;
    Ok(secret)
}

/// What a command was tried out with, so that it is tried again when that changed. What else it
/// gets access to stays the same while the daemon runs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Tried {
    words: Vec<String>,
    harness: Option<&'static str>,
    workforce: Option<WorkforceId>,
}

/// What came of the last probe of a command.
#[derive(Clone, Debug)]
enum Last {
    Passed(SandboxCommand),
    /// With the hash of the command as it was, unless it was not even found.
    Failed {
        contents: Option<blake3::Hash>,
        fault: SandboxFault,
        at: Instant,
    },
}

/// The sandbox commands this daemon tried out.
#[derive(Default)]
pub(crate) struct Probes {
    last: tokio::sync::Mutex<BTreeMap<Tried, Last>>,
}

impl Probes {
    /// The command of `config`, tried out unless it passed as it is now already. One that failed
    /// is tried again once it changed, or after [`RETRY_FAILED`].
    pub(crate) async fn passed(
        &self,
        config: &SandboxCommandConfig,
        on: ProbeOn<'_>,
    ) -> Result<SandboxCommand, SandboxFault> {
        let tried = Tried {
            words: config.command.clone(),
            harness: on.harness.map(KnownHarness::name),
            workforce: on.workforce,
        };
        // Held while it runs, so that sessions that start at once wait for one probe.
        let mut last = self.last.lock().await;
        let config_files = match last.get(&tried) {
            Some(Last::Passed(command)) => command.config_files.clone(),
            Some(Last::Failed { .. }) | None => Vec::new(),
        };
        let now = SandboxCommand::find(config, config_files);
        match (last.get(&tried), &now) {
            (Some(Last::Passed(command)), Ok(now)) if command.contents == now.contents => {
                return Ok(command.clone());
            }
            (
                Some(Last::Failed {
                    contents: Some(contents),
                    fault,
                    at,
                }),
                Ok(now),
            ) if *contents == now.contents && at.elapsed() < RETRY_FAILED => {
                return Err(fault.clone());
            }
            _ => {}
        }
        let result = match &now {
            Ok(_) => probe(config, on).await,
            Err(fault) => Err(fault.clone()),
        };
        let (outcome, result) = match result {
            Ok(probed) => {
                tracing::info!(
                    "the sandbox command `{}` passed the probe{}",
                    probed.command,
                    match &probed.direct_connection {
                        Some(Attempt::Worked) => "; a connection past any proxy gets out",
                        Some(Attempt::Failed(_)) => "; no connection past any proxy gets out",
                        None => "",
                    }
                );
                if !probed.said.is_empty() {
                    tracing::info!("the sandbox command said: {}", probed.said);
                }
                (Last::Passed(probed.command.clone()), Ok(probed.command))
            }
            Err(fault) => (
                Last::Failed {
                    contents: now.ok().map(|command| command.contents),
                    fault: fault.clone(),
                    at: Instant::now(),
                },
                Err(fault),
            ),
        };
        last.insert(tried, outcome);
        result
    }
}
