//! `wf daemon`: starting, stopping and restarting the daemon in the background.

mod common;

use std::process::Command;

use common::{Sandbox, output};
use wf_cli::cli::DaemonArgs;
use wf_daemon::DataDir;

/// `wf` in `sandbox`, without the runtime directory: the daemon this test process starts, which
/// reads none, must listen where every `wf` here looks.
fn wf(sandbox: &Sandbox, args: &[&str]) -> Command {
    let mut command = sandbox.command(args);
    command.env_remove("XDG_RUNTIME_DIR");
    command
}

fn run(sandbox: &Sandbox, args: &[&str]) -> String {
    let output = output(&mut wf(sandbox, args));
    assert!(
        output.status.success(),
        "wf {args:?} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

/// Stops the daemon when the test ends, also when it fails.
struct StopsTheDaemon<'a>(&'a Sandbox);

impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = wf(self.0, &["daemon", "stop"]).output();
    }
}

/// The dashboard starts the daemon and stays open; this test process stands in for it.
#[test]
fn the_daemon_stops_and_restarts_while_the_process_that_started_it_runs() {
    let sandbox = Sandbox::new();
    run(&sandbox, &["init", "--name", "demo"]);
    let data = DataDir::new(sandbox.data.join("workforce"));
    let _stops = StopsTheDaemon(&sandbox);
    wf_cli::daemon::spawn_daemon(
        wf(&sandbox, &[]),
        DaemonArgs {
            no_network: true,
            ..Default::default()
        },
        &data,
    )
    .unwrap();
    assert!(run(&sandbox, &["daemon", "status"]).starts_with("the daemon runs (pid "));

    let stopped = run(&sandbox, &["daemon", "stop"]);
    assert!(stopped.starts_with("stopped the daemon (pid "), "{stopped}");
    let status = run(&sandbox, &["daemon", "status"]);
    assert!(status.starts_with("the daemon does not run"), "{status}");

    wf_cli::daemon::spawn_daemon(
        wf(&sandbox, &[]),
        DaemonArgs {
            no_network: true,
            ..Default::default()
        },
        &data,
    )
    .unwrap();
    let restarted = output(&mut wf(&sandbox, &["daemon", "restart", "--no-network"]));
    assert!(
        restarted.status.success(),
        "{}",
        String::from_utf8_lossy(&restarted.stderr)
    );
    assert!(String::from_utf8_lossy(&restarted.stdout).starts_with("the daemon runs (pid "));
}
