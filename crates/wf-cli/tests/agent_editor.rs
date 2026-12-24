//! Agents are added and edited as drafts in `$EDITOR`, from the commands and the dashboard.

use serde_json::Value;

mod common;

use common::terminal::{AtTerminal, skip_without_terminal};
use common::{BackgroundDaemon, Sandbox};

/// The keys that pick a field in the edit menu of an agent.
const MENU_START: &str = "2";
const MENU_PERMISSIONS: &str = "3";
const MENU_SESSIONS_HERE: &str = "6";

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
