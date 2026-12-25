//! `wf daemon`: runs the daemon of this machine, in this terminal or in the background.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use rustix::process::{Pid, Signal};
use serde::Serialize;
use wf_core::remedy::{Advised, Remedy};
use wf_net::Network;

use crate::cli::{DaemonArgs, DaemonCommand};
use crate::commands::emit;
use crate::network::network_for;
use crate::report::advised;
use wf_daemon::DataDir;
use wf_daemon::machine_config::MachineConfig;

/// How long `wf daemon start` waits for the daemon to answer.
const START_WAIT: Duration = Duration::from_secs(30);
/// How long `wf daemon stop` waits for the daemon to exit.
const STOP_WAIT: Duration = Duration::from_secs(45);
/// What the daemon logs unless `WF_LOG` says otherwise.
const DEFAULT_LOG_FILTER: &str = "warn,wf_daemon=info,wf_net=info,wf_cli=info";

pub fn daemon(json: bool, command: DaemonCommand, data: DataDir) -> anyhow::Result<()> {
    match command {
        DaemonCommand::Start(args) => start(json, args, &data),
        DaemonCommand::Stop => stop(json, &data),
        DaemonCommand::Restart(args) => restart(json, args, &data),
        DaemonCommand::Status => emit(json, &status(&data), render_status),
        DaemonCommand::Log => log(&data),
        DaemonCommand::Run(args) => run(json, args, data),
    }
}

#[derive(Serialize)]
struct DaemonStatus {
    running: bool,
    /// Only known for a daemon that runs.
    pid: Option<u32>,
    socket: PathBuf,
    log: PathBuf,
}

fn status(data: &DataDir) -> DaemonStatus {
    let (running, pid) = match daemon_process(data) {
        DaemonProcess::Stopped => (false, None),
        DaemonProcess::Running { pid } => (true, pid),
    };
    DaemonStatus {
        running,
        pid,
        socket: data.daemon_socket(),
        log: data.daemon_log(),
    }
}

/// Whether a daemon answers on the socket, and which process it says it is.
enum DaemonProcess {
    Stopped,
    Running { pid: Option<u32> },
}

/// The pid comes from the handshake. A daemon whose handshake this build cannot complete (it
/// speaks another protocol version, or does not know our token) still answers on the socket, so
/// its pid file, which it wrote itself, is read in the handshake's place.
fn daemon_process(data: &DataDir) -> DaemonProcess {
    match data.connect_daemon() {
        Ok(Some(client)) => DaemonProcess::Running {
            pid: Some(client.pid()),
        },
        Ok(None) => DaemonProcess::Stopped,
        Err(_) if answers(&data.daemon_socket()) => DaemonProcess::Running {
            pid: running_pid(data),
        },
        Err(_) => DaemonProcess::Stopped,
    }
}

fn render_status(status: &DaemonStatus) -> String {
    match (status.running, status.pid) {
        (true, Some(pid)) => format!(
            "the daemon runs (pid {pid}); it logs to {}, shown by `wf daemon log`\n",
            status.log.display()
        ),
        (true, None) => format!(
            "the daemon runs in a terminal, listening on {}\n",
            status.socket.display()
        ),
        (false, _) => "the daemon does not run; start it with `wf daemon start`\n".to_string(),
    }
}

fn log(data: &DataDir) -> anyhow::Result<()> {
    let path = data.daemon_log();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(advised(
                format!("there is no daemon log yet at {}", path.display()),
                Remedy::run("start the daemon, which writes it", "wf daemon start"),
            ));
        }
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    crate::interactive::page(&String::from_utf8_lossy(&bytes))
}

fn start(json: bool, args: DaemonArgs, data: &DataDir) -> anyhow::Result<()> {
    refuse_unreadable_machine_config()?;
    spawn_daemon(this_wf()?, args, data)?;
    emit(json, &status(data), render_status)
}

/// Stops the daemon if one runs, then starts one of this binary in the background. A machine
/// config the new daemon could not read is refused first, so the old daemon and its sessions go
/// on.
fn restart(json: bool, args: DaemonArgs, data: &DataDir) -> anyhow::Result<()> {
    refuse_unreadable_machine_config()?;
    if stop_running(data)?.is_none() && !json {
        eprintln!("the daemon did not run; starting it");
    }
    start(json, args, data)
}

/// Fails when the machine config cannot be read, as a daemon started with it would start no agent
/// until it is fixed. A daemon started by itself, as with the dashboard, runs regardless and
/// shows it as a machine fault.
fn refuse_unreadable_machine_config() -> anyhow::Result<()> {
    let Some(path) = MachineConfig::path_from_env() else {
        return Ok(());
    };
    match MachineConfig::load(&path) {
        Ok(_) => Ok(()),
        Err(error) => Err(anyhow::Error::from(error).context(Advised::new(
            "the machine config cannot be read, so no agent would start",
            Remedy::new("fix it, then start the daemon again"),
        ))),
    }
}

/// A daemon this command started in the background, which outlives it.
pub struct StartedDaemon {
    pid: u32,
    log: PathBuf,
}

impl std::fmt::Display for StartedDaemon {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "started the daemon (pid {}); it logs to {}; `wf daemon stop` stops it",
            self.pid,
            self.log.display()
        )
    }
}

/// The binary of this command, to run as the daemon.
pub fn this_wf() -> anyhow::Result<Command> {
    Ok(Command::new(
        std::env::current_exe().context("finding the wf binary")?,
    ))
}

/// Starts the daemon in the background as `wf daemon run` and waits until it answers.
///
/// A thread of this process waits for the daemon to exit, so that a process that outlives it,
/// as the dashboard does, leaves no zombie behind: `wf daemon stop` would take that for a daemon
/// that still runs.
pub fn spawn_daemon(
    mut command: Command,
    args: DaemonArgs,
    data: &DataDir,
) -> anyhow::Result<StartedDaemon> {
    if answers(&data.daemon_socket()) {
        return Err(advised(
            "the daemon already runs",
            Remedy::run("see where it logs", "wf daemon status"),
        ));
    }
    std::fs::create_dir_all(data.root())
        .with_context(|| format!("creating {}", data.root().display()))?;
    let log_path = data.daemon_log();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("opening {}", log_path.display()))?;
    command.args(["daemon", "run"]);
    if let Some(relay) = &args.relay {
        command.args(["--relay", relay]);
    }
    if args.no_network {
        command.arg("--no-network");
    }
    // Its own process group, so an interrupt in this terminal does not stop it.
    command
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0);
    let mut child = command.spawn().context("starting the daemon")?;
    let deadline = Instant::now() + START_WAIT;
    while !answers(&data.daemon_socket()) {
        if let Some(exit) = child.try_wait()? {
            bail!(
                "the daemon stopped as it started ({exit}); the end of {} (all of it in `wf daemon log`):\n{}",
                log_path.display(),
                wf_daemon::command::tail(&log_path, 20).unwrap_or_default()
            );
        }
        if Instant::now() > deadline {
            return Err(advised(
                format!("the daemon did not answer within {}s", START_WAIT.as_secs()),
                Remedy::run(format!("see {}", log_path.display()), "wf daemon log"),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let pid = child.id();
    std::thread::spawn(move || child.wait());
    Ok(StartedDaemon { pid, log: log_path })
}

fn stop(json: bool, data: &DataDir) -> anyhow::Result<()> {
    let stopped = stop_running(data)?;
    emit(json, &status(data), |status| match stopped {
        Some(pid) => format!("stopped the daemon (pid {pid})\n"),
        None => render_status(status),
    })
}

/// Stops the daemon and waits until it has exited; the process id of the one that ran.
fn stop_running(data: &DataDir) -> anyhow::Result<Option<u32>> {
    // The socket names the process: a pid file left by a crash may name any other.
    let pid = match daemon_process(data) {
        DaemonProcess::Stopped => return Ok(None),
        DaemonProcess::Running { pid: Some(pid) } => pid,
        DaemonProcess::Running { pid: None } => {
            return Err(advised(
                format!(
                    "a daemon answers on {} but does not say which process it is",
                    data.daemon_socket().display()
                ),
                Remedy::new("stop it by its process id, or from the terminal it runs in"),
            ));
        }
    };
    rustix::process::kill_process(pid_of(pid)?, Signal::TERM)
        .with_context(|| format!("stopping the daemon (pid {pid})"))?;
    let deadline = Instant::now() + STOP_WAIT;
    while alive(pid) {
        if Instant::now() > deadline {
            bail!(
                "the daemon (pid {pid}) did not stop within {}s",
                STOP_WAIT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(Some(pid))
}

fn run(json: bool, args: DaemonArgs, data: DataDir) -> anyhow::Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("WF_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(DEFAULT_LOG_FILTER));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .init();
    let mut panics = wf_daemon::watch_panics();
    wf_daemon::raise_open_file_limit();

    let device = data.device()?.ok_or_else(|| {
        advised(
            "no device key",
            Remedy::new("run `wf init` or `wf join` first"),
        )
    })?;
    let socket = data.daemon_socket();
    if answers(&socket) {
        bail!("a daemon is already listening on {}", socket.display());
    }
    let launch = wf_daemon::Launch {
        data_dir: data.clone(),
        socket: socket.clone(),
        network: if args.no_network {
            Network::Direct
        } else {
            network_for(args.relay.as_deref())?
        },
        harnesses: Default::default(),
        machine_config: MachineConfig::path_from_env(),
        wf_binary: Some(std::env::current_exe().context("finding the wf binary")?),
        machine: wf_nono::Machine::from_env().context("HOME is not set")?,
        intervals: Default::default(),
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let pid_file = data.daemon_pid();
    runtime.block_on(async {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let daemon = wf_daemon::Daemon::start(launch, device.clone()).await?;
        std::fs::write(&pid_file, std::process::id().to_string())
            .with_context(|| format!("writing {}", pid_file.display()))?;
        tracing::info!(
            device = %device.key(),
            socket = %socket.display(),
            "the daemon runs"
        );
        emit(
            json,
            &DaemonView {
                device: device.key().to_string(),
                socket: socket.display().to_string(),
            },
            |view| {
                format!(
                    "daemon of device {} listening on {}; interrupt to stop\n",
                    view.device, view.socket
                )
            },
        )?;
        let mut panicked = None;
        let served = std::sync::Arc::clone(&daemon)
            .serve(async {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                    report = panics.first() => panicked = Some(report),
                }
            })
            .await;
        tracing::info!("the daemon stops; its sessions resume when it starts again");
        daemon.halt().await;
        if read_pid(&pid_file) == Some(std::process::id()) {
            let _ = std::fs::remove_file(&pid_file);
        }
        served?;
        match panicked {
            Some(report) => bail!("the daemon stopped because a task of it panicked: {report}"),
            None => Ok(()),
        }
    })
}

#[derive(Serialize)]
struct DaemonView {
    device: String,
    socket: String,
}

/// Whether a daemon listens on `socket`.
fn answers(socket: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(socket).is_ok()
}

/// The process id in the pid file, if that process still runs.
fn running_pid(data: &DataDir) -> Option<u32> {
    read_pid(&data.daemon_pid()).filter(|pid| alive(*pid))
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn alive(pid: u32) -> bool {
    pid_of(pid).is_ok_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

fn pid_of(pid: u32) -> anyhow::Result<Pid> {
    i32::try_from(pid)
        .ok()
        .and_then(Pid::from_raw)
        .with_context(|| format!("{pid} is not a process id"))
}
