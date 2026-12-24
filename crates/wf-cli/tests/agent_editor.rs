//! Agents are added and edited as drafts in `$EDITOR`, from the commands and the dashboard.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::Value;

mod common;

use common::terminal::{AtTerminal, skip_without_terminal};
use common::{BackgroundDaemon, Sandbox, fake_agent};

/// The keys that pick a field in the edit menu of an agent.
const MENU_MODEL: &str = "1";
const MENU_START: &str = "3";
const MENU_PERMISSIONS: &str = "4";
const MENU_SESSIONS_HERE: &str = "7";

/// A workforce with the agent `coder`, whose daemon runs, so that others can write while an editor
/// is open.
fn with_coder(sandbox: &Sandbox) -> BackgroundDaemon<'_> {
    sandbox.run(&["init", "--name", "demo"]);
    sandbox.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let daemon = BackgroundDaemon(sandbox);
    sandbox.json(&["daemon", "start", "--no-network"]);
    daemon
}

/// `wf` with `args` in a terminal, with an editor that shows the draft, and applies the `sed`
/// expression typed to it.
fn at_terminal(sandbox: &Sandbox, args: &[&str]) -> AtTerminal {
    let editor = sandbox.root.path().join("editor");
    std::fs::write(
        &editor,
        "echo editing\n\
         /bin/cat \"$1\"\n\
         read -r line\n\
         /usr/bin/sed \"$line\" \"$1\" > \"$1.new\"\n\
         /bin/cat \"$1.new\" > \"$1\"\n\
         /bin/rm \"$1.new\"\n",
    )
    .unwrap();
    let mut command = sandbox.command(args);
    command.env("VISUAL", format!("/bin/sh '{}'", editor.display()));
    AtTerminal::spawn(command)
}

fn agent(sandbox: &Sandbox, name: &str) -> Value {
    let agents = sandbox.json(&["agent", "list"]);
    let label = format!("@ada/{name}");
    let mut agents = agents.as_array().unwrap().iter();
    let found = agents.find(|agent| agent["id"] == label.as_str());
    found.unwrap_or_else(|| panic!("no {label}")).clone()
}

fn events(sandbox: &Sandbox) -> usize {
    sandbox.json(&["log"]).as_array().unwrap().len()
}

#[test]
fn an_edit_in_the_editor_leaves_what_was_edited_elsewhere_meanwhile() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let mut edit = at_terminal(&sandbox, &["agent", "edit", "coder"]);
    let shown = edit.wait_for("park_timeout = \"2h\"");
    assert!(!shown.contains("name ="), "{shown}");
    sandbox.run(&["agent", "edit", "coder", "--model", "deep"]);
    edit.press("s/nudges = 3/nudges = 5/\n");
    edit.wait_for("updated agent coder");
    assert!(edit.wait().success());
    let coder = agent(&sandbox, "coder");
    assert_eq!(coder["model"], "deep");
    assert_eq!(coder["nudges"], 5);
}

#[test]
fn an_edit_that_changes_nothing_writes_no_event() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let before = events(&sandbox);
    let mut edit = at_terminal(&sandbox, &["agent", "edit", "coder"]);
    edit.wait_for("park_timeout");
    edit.press("\n");
    edit.wait_for("nothing changed");
    assert!(edit.wait().success());
    let error = sandbox.fail(&["agent", "edit", "coder"]);
    assert!(error.contains("nothing to change"), "{error}");
    assert_eq!(events(&sandbox), before);
}

#[test]
fn an_agent_is_added_in_the_editor_from_the_flags_given() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let error = sandbox.fail(&["agent", "add", "grace"]);
    assert!(error.contains("missing --harness"), "{error}");
    let before = events(&sandbox);
    let args = ["agent", "add", "grace", "--capability", "rust"];
    let mut untouched = at_terminal(&sandbox, &args);
    untouched.wait_for("park_timeout");
    untouched.press("\n");
    untouched.wait_for("nothing created");
    assert!(untouched.wait().success());
    assert_eq!(events(&sandbox), before);

    // What the draft refuses comes back with the reason.
    let mut add = at_terminal(&sandbox, &args);
    add.wait_for("capabilities = [\"rust\"]");
    add.press("s/harness = \"\"/harness = \"claud-code\"/\n");
    add.wait_for("wf-error: this machine cannot start the harness `claud-code`");
    add.press("s/claud-code/claude-code/; s/manual\"/auto\"/\n");
    add.wait_for("defined agent grace; this device runs it");
    assert!(add.wait().success());
    let grace = agent(&sandbox, "grace");
    assert_eq!(grace["harness"], "claude-code");
    assert_eq!(grace["start"], "auto");
    assert_eq!(grace["capabilities"], serde_json::json!(["rust"]));
}

#[test]
fn the_dashboard_edits_and_adds_agents_and_keeps_a_text_that_was_not_saved() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let mut dashboard = at_terminal(&sandbox, &[]);
    dashboard.wait_for("j/k move");
    dashboard.press("3");
    dashboard.wait_for("e edit");
    dashboard.press("e");
    dashboard.wait_for("nudges = 3");
    sandbox.json(&["daemon", "stop"]);
    dashboard.press("s/nudges = 3/nudges = 5/\n");
    dashboard.wait_for("your text is kept: e");
    sandbox.json(&["daemon", "start", "--no-network"]);
    // Edited elsewhere before the text is saved: that stays.
    sandbox.run(&["agent", "edit", "coder", "--model", "deep"]);
    dashboard.wait_until("the daemon to be back", |screen| {
        !screen.contents().contains("error: ") && screen.contents().contains("deep")
    });
    dashboard.press("e");
    dashboard.wait_for("nudges = 5");
    dashboard.press("\n");
    dashboard.wait_for("updated agent coder");
    let coder = agent(&sandbox, "coder");
    assert_eq!(coder["model"], "deep");
    assert_eq!(coder["nudges"], 5);

    dashboard.press("n");
    dashboard.wait_for("harness = \"\"");
    dashboard.press("s/^name = .*/name = \"grace\"/; s/harness = \"\"/harness = \"opencode\"/\n");
    dashboard.wait_for("defined agent grace");
    assert_eq!(agent(&sandbox, "grace")["harness"], "opencode");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

/// How many sessions of each agent this device runs, as its profile says.
fn hosted(sandbox: &Sandbox) -> Value {
    sandbox.json(&["device", "list"])[0]["agents"].clone()
}

#[test]
fn the_edit_menu_of_the_dashboard_changes_one_thing_with_one_event() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    sandbox.run(&["agent", "edit", "coder", "--model", "deep"]);
    sandbox.run(&["device", "edit", "--agent", "other=2"]);
    let mut dashboard = at_terminal(&sandbox, &[]);
    dashboard.wait_for("j/k move");
    dashboard.press("3E");
    dashboard.wait_for("edit coder");
    // Edited elsewhere while the menu is open: that stays.
    sandbox.run(&["agent", "edit", "coder", "--nudges", "5"]);
    let before = events(&sandbox);
    dashboard.press(MENU_PERMISSIONS);
    dashboard.wait_for("permissions of coder");
    dashboard.press("j\r");
    dashboard.wait_for("set the permissions of coder to ask");
    assert_eq!(events(&sandbox), before + 1);
    let coder = agent(&sandbox, "coder");
    assert_eq!(coder["permissions"], "ask");
    assert_eq!(coder["nudges"], 5);
    assert_eq!(coder["model"], "deep");

    // The value it has already writes nothing.
    dashboard.press("E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_PERMISSIONS);
    dashboard.wait_for("permissions of coder");
    dashboard.press("\r");
    dashboard.wait_for("nothing changed");
    assert_eq!(events(&sandbox), before + 1);

    dashboard.press("E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_START);
    dashboard.wait_for("start of coder");
    dashboard.press("j\r");
    dashboard.wait_for("set the start of coder to auto; this device runs it");
    assert_eq!(
        hosted(&sandbox),
        serde_json::json!({"coder": 1, "other": 2})
    );

    dashboard.press("E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_SESSIONS_HERE);
    dashboard.wait_for("sessions of coder on this device");
    dashboard.press("jj\r");
    dashboard.wait_for("this device runs up to 3 of coder at once, but 1 in all");
    assert_eq!(
        hosted(&sandbox),
        serde_json::json!({"coder": 3, "other": 2})
    );

    dashboard.press("E");
    dashboard.wait_for("up to 3");
    dashboard.press(MENU_SESSIONS_HERE);
    dashboard.wait_for("sessions of coder on this device");
    dashboard.press("kkk\r");
    dashboard.wait_for("this device no longer runs coder");
    assert_eq!(hosted(&sandbox), serde_json::json!({"other": 2}));

    // A change of another field does not have this device run it again.
    dashboard.press("E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_PERMISSIONS);
    dashboard.wait_for("permissions of coder");
    dashboard.press("k\r");
    dashboard.wait_for("set the permissions of coder to allow");
    assert_eq!(hosted(&sandbox), serde_json::json!({"other": 2}));
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

/// Has `claude-code` write its process id, wait until the returned file is there, and then be the
/// fake agent, which offers the models `fast` and `deep`.
fn slow_harness(sandbox: &Sandbox) -> (PathBuf, PathBuf) {
    let pid = sandbox.root.path().join("harness-pid");
    let go = sandbox.root.path().join("harness-go");
    let script = format!(
        "#!/bin/sh\n\
         echo $$ > '{pid}.new'\n\
         /bin/mv '{pid}.new' '{pid}'\n\
         tries=0\n\
         until [ -e '{go}' ] || [ $tries = 1200 ]; do /bin/sleep 0.05; tries=$((tries + 1)); done\n\
         exec '{agent}'\n",
        pid = pid.display(),
        go = go.display(),
        agent = fake_agent().display()
    );
    std::fs::write(sandbox.bin.join("claude-agent-acp"), script).unwrap();
    (pid, go)
}

/// Waits until `reached` holds, failing the test if that takes over half a minute.
fn wait_until(what: &str, reached: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !reached() {
        assert!(Instant::now() < deadline, "{what} never came");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Opens the dashboard with the prompt for the model of `coder`, whose harness is being asked.
fn asking_for_models(sandbox: &Sandbox) -> AtTerminal {
    let mut dashboard = at_terminal(sandbox, &[]);
    dashboard.wait_for("j/k move");
    dashboard.press("3E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_MODEL);
    dashboard.wait_for("asking claude-code for its models");
    dashboard
}

#[test]
fn a_model_is_typed_while_the_harness_is_asked_and_picked_once_it_answers() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let (_, go) = slow_harness(&sandbox);
    let mut dashboard = asking_for_models(&sandbox);
    dashboard.press("mine\r");
    dashboard.wait_for("set the model of coder to mine");
    assert_eq!(agent(&sandbox, "coder")["model"], "mine");

    dashboard.press("E");
    dashboard.wait_for("edit coder");
    dashboard.press(MENU_MODEL);
    dashboard.wait_for("asking claude-code for its models");
    std::fs::write(go, "").unwrap();
    dashboard.wait_for("the harness's own choice, now");
    dashboard.press("dee");
    dashboard.wait_for("the name as typed: \"dee\"");
    dashboard.press("\r");
    dashboard.wait_for("set the model of coder to deep");
    assert_eq!(agent(&sandbox, "coder")["model"], "deep");
    dashboard.press("q");
    assert!(dashboard.wait().success());
}

#[test]
fn a_harness_asked_for_its_models_ends_with_the_dashboard() {
    if skip_without_terminal() {
        return;
    }
    let sandbox = Sandbox::new();
    let _daemon = with_coder(&sandbox);
    let (pid_file, _) = slow_harness(&sandbox);
    for ending in [None, Some(libc::SIGTERM), Some(libc::SIGHUP)] {
        let mut dashboard = asking_for_models(&sandbox);
        wait_until("the harness", || pid_file.exists());
        let harness: i32 = (std::fs::read_to_string(&pid_file).unwrap().trim())
            .parse()
            .unwrap();
        std::fs::remove_file(&pid_file).unwrap();
        // SAFETY: signal 0 only asks whether the process is there.
        let runs = || unsafe { libc::kill(harness, 0) } == 0;
        assert!(runs());
        match ending {
            None => dashboard.press("\x1b"),
            Some(signal) => {
                let dashboard = i32::try_from(dashboard.child.id()).unwrap();
                // SAFETY: kill touches no memory; the child was not waited for, so its id is
                // still its own.
                assert_eq!(unsafe { libc::kill(dashboard, signal) }, 0);
            }
        }
        if ending.is_none() {
            dashboard.wait_for("j/k move");
            dashboard.press("q");
        }
        dashboard.wait();
        wait_until("the end of the harness", || !runs());
    }
}
