//! Runs the dashboard of the real `wf` binary in a terminal of its own.

use std::num::NonZeroU16;

mod common;

use common::terminal::{AtTerminal, skip_without_terminal};
use common::{BackgroundDaemon, Sandbox, short};

#[test]
fn the_dashboard_starts_the_daemon_when_none_runs_and_says_so() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    assert_eq!(sandbox.json(&["daemon", "status"])["running"], false);

    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = AtTerminal::spawn(sandbox.command(&[]));
    let screen = dashboard.wait_for("started the daemon (pid ");
    let status = sandbox.json(&["daemon", "status"]);
    let said = format!(
        "started the daemon (pid {}); it logs to {}",
        status["pid"],
        status["log"].as_str().unwrap()
    );
    // What is wider than the terminal is cut.
    let line = screen
        .lines()
        .find(|line| line.contains("started the daemon"))
        .unwrap();
    let line = line.trim().trim_start_matches("✓ ");
    assert!(
        said.starts_with(line) || line.starts_with(&said),
        "{screen}"
    );
    let pid = &status["pid"];
    dashboard.press("q");
    assert!(dashboard.wait().success());

    // It runs on after the dashboard, as one started by hand does.
    let status = sandbox.json(&["daemon", "status"]);
    assert_eq!(status["running"], true, "{status}");
    assert_eq!(&status["pid"], pid);
    assert_eq!(sandbox.json(&["daemon", "stop"])["running"], false);
}

/// A workforce with its dashboard open, whose daemon the dashboard started.
fn open_dashboard(sandbox: &Sandbox, environment: &[(&str, &str)]) -> AtTerminal {
    let mut command = sandbox.command(&[]);
    command.envs(environment.iter().copied());
    let mut dashboard = AtTerminal::spawn(command);
    dashboard.wait_for("started the daemon");
    dashboard
}

#[test]
fn open_shows_the_task_or_bundle_the_id_names() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let task = sandbox.add(&["--title", "Parse lazily", "--body", "Only what is read."]);
    let bundle = sandbox.json(&[
        "bundle",
        "add",
        "--title",
        "Release",
        "--body",
        "All the release needs.",
    ]);
    let bundle = short(bundle["id"].as_str().unwrap());

    // Only a detail shows the body.
    for (id, body) in [
        (task.as_str(), "Only what is read."),
        (bundle, "All the release needs."),
    ] {
        let mut dashboard = AtTerminal::spawn(sandbox.command(&["--open", id]));
        dashboard.wait_for(body);
        dashboard.press("q");
        assert!(dashboard.wait().success());
    }
}

#[test]
fn the_dashboard_stays_open_while_the_daemon_is_away_and_goes_on_once_it_is_back() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    sandbox.json(&["daemon", "stop"]);
    // Keys, one of which asks the workforce for something, and a resize.
    dashboard.press("2");
    dashboard.wait_for("the daemon is restarting");
    dashboard.press("34");
    dashboard.resize(NonZeroU16::new(100).unwrap());
    dashboard.press("2");
    dashboard.wait_until("the narrower window", |screen| {
        screen
            .contents()
            .lines()
            .any(|line| line.chars().count() == 100 && line.chars().all(|cell| cell == '─'))
    });

    sandbox.json(&["daemon", "start", "--no-network"]);
    sandbox.add(&["--title", "Written while it was open"]);
    let screen = dashboard.wait_for("Written while it was open");
    assert!(!screen.contains("restarting"), "{screen}");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

#[test]
fn a_terminated_dashboard_restores_the_terminal() {
    if skip_without_terminal() {
        return;
    }
    use std::os::unix::process::ExitStatusExt;

    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    assert!(dashboard.is_raw());
    let pid = i32::try_from(dashboard.child.id()).unwrap();
    // SAFETY: kill touches no memory; the child was not waited for, so its id is still its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    dashboard.wait_until("the terminal as it was", |screen| {
        !screen.alternate_screen()
            && !screen.hide_cursor()
            && !screen.bracketed_paste()
            && screen.mouse_protocol_mode() == vt100::MouseProtocolMode::None
    });
    assert_eq!(dashboard.wait().signal(), Some(libc::SIGTERM));
    assert!(!dashboard.is_raw());
}

#[test]
fn ctrl_c_in_the_editor_leaves_the_dashboard_open() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    // An editor that shows the file, lives on after ctrl+c, and ends with enter. `cat` waits for
    // ctrl+c, not the shell: a shell runs its trap only once `read` returns when the signal
    // comes just before it, while `cat` ends by the signal whenever it comes.
    let editor = sandbox.root.path().join("editor");
    std::fs::write(
        &editor,
        "trap : INT\n/bin/cat \"$1\" -\necho interrupted\nuntil read line; do :; done\n",
    )
    .unwrap();
    let editor = format!("/bin/sh '{}'", editor.display());
    let mut dashboard = open_dashboard(&sandbox, &[("VISUAL", &editor)]);
    dashboard.press("n");
    dashboard.wait_for("title = \"\"");
    dashboard.press("\x03");
    dashboard.wait_for("interrupted");
    dashboard.press("\n");
    dashboard.wait_for("nothing created: the title is empty");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

/// An editor that shows the file, and with a line typed makes that the title, at priority P2.
fn title_editor(sandbox: &Sandbox) -> String {
    let editor = sandbox.root.path().join("editor");
    std::fs::write(
        &editor,
        "echo editing\n\
         /bin/cat \"$1\"\n\
         read line\n\
         [ -z \"$line\" ] || printf '+++\\ntitle = \"%s\"\\npriority = \"P2\"\\n+++\\n' \"$line\" > \"$1\"\n",
    )
    .unwrap();
    format!("/bin/sh '{}'", editor.display())
}

#[test]
fn a_kept_edit_leaves_what_was_changed_elsewhere_meanwhile() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let editor = title_editor(&sandbox);
    let item = sandbox.add(&["--title", "Parse lazily", "--priority", "P2"]);
    let mut dashboard = open_dashboard(&sandbox, &[("VISUAL", &editor)]);

    dashboard.press("2");
    dashboard.wait_for("Parse lazily");
    dashboard.press("e");
    dashboard.wait_for("editing");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("Parse eagerly\n");
    dashboard.wait_for("your text is kept: e");
    sandbox.json(&["daemon", "start", "--no-network"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ")
    });
    sandbox.run(&["task", "edit", &item, "--priority", "P0"]);
    // The kept text is saved onto an item the dashboard knows to have changed.
    dashboard.wait_for("P0");
    dashboard.press("e");
    dashboard.wait_for("title = \"Parse eagerly\"");
    dashboard.press("\n");
    dashboard.wait_for("edited #");
    let shown = sandbox.json(&["task", "show", &item]);
    assert_eq!(shown["title"], "Parse eagerly", "{shown}");
    assert_eq!(shown["priority"], "P0", "{shown}");
}

#[test]
fn a_text_that_could_not_be_sent_is_kept_until_it_is() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let editor = title_editor(&sandbox);
    let item = sandbox.add(&["--title", "Parse lazily"]);
    let mut dashboard = open_dashboard(&sandbox, &[("VISUAL", &editor)]);

    dashboard.press("2");
    dashboard.wait_for("Parse lazily");
    dashboard.press("cHalf a day of thought");
    dashboard.wait_for("Half a day of thought");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("\r");
    dashboard.wait_for("your text is kept: c, then ↑");
    sandbox.json(&["daemon", "start", "--no-network"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ")
    });
    dashboard.press("c\x1b[A\r");
    dashboard.wait_for("commented on #");
    let shown = sandbox.run(&["task", "show", &item]);
    assert_eq!(shown.matches("Half a day of thought").count(), 1, "{shown}");

    dashboard.press("n");
    dashboard.wait_for("editing");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("Written once\n");
    dashboard.wait_for("your text is kept: n");
    sandbox.json(&["daemon", "start", "--no-network"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ")
    });
    dashboard.press("n");
    dashboard.wait_for("title = \"Written once\"");
    dashboard.press("\n");
    dashboard.wait_for("created #");
    let listed = sandbox.run(&["task", "list"]);
    assert_eq!(listed.matches("Written once").count(), 1, "{listed}");
}

#[test]
fn answering_a_blocker_that_was_resolved_meanwhile_says_so_and_keeps_the_answer() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    // With a commit, so that the blocker alone waits, and not also a target that is missing.
    wf_vcs::testing::init_repository(&sandbox.repository);
    sandbox.run(&["init", "--name", "demo"]);
    let _daemon = BackgroundDaemon(&sandbox);
    let item = sandbox.add(&["--title", "Parse lazily"]);
    let mut dashboard = open_dashboard(&sandbox, &[]);
    let blocker = sandbox.json(&["comment", &item, "Which crate?", "--block"]);
    let blocker = short(blocker["event"].as_str().unwrap());
    dashboard.wait_for("Which crate?");
    dashboard.press("rThe first one");
    dashboard.wait_for("The first one");
    sandbox.run(&["comment", &item, "The second one", "--resolve", blocker]);
    dashboard.press("\r");
    let screen = dashboard.wait_for("your text is kept: c, then ↑");
    assert!(
        screen.contains("@ada resolved the blocker on #"),
        "{screen}"
    );
    assert!(!screen.contains("refused"), "{screen}");
}
