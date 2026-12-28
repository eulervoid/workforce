//! Runs the real `wf` binary through the demo script of the M0 plan.

use std::os::unix::fs::PermissionsExt;

use serde_json::Value;

mod common;

use common::{BackgroundDaemon, Sandbox, comments, short};

fn titles(items: &Value) -> Vec<String> {
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn items_are_listed_by_label_and_priority() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf.add(&[
        "--title",
        "Urgent fix",
        "--priority",
        "P0",
        "--label",
        "bug",
    ]);
    wf.add(&["--title", "Later", "--priority", "P3"]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--label", "bug"])),
        ["Urgent fix"]
    );
    assert_eq!(
        titles(&wf.json(&["task", "list", "--priority", "P3"])),
        ["Later"]
    );
    let error = wf.fail(&["task", "list", "--state", "nowhere"]);
    assert!(error.contains("draft, open, active"), "{error}");
    let draft = wf.add(&["--title", "Think first", "--draft"]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--state", "draft"])),
        ["Think first"]
    );
    assert!(!titles(&wf.json(&["task", "list", "--ready"])).contains(&"Think first".to_string()));
    assert_eq!(
        titles(&wf.json(&["task", "list", "--state", "draft,open", "--priority", "P3"])),
        ["Later"]
    );
    let opened = wf.run(&["task", "open", short(&draft)]);
    assert!(opened.contains("opened #"), "{opened}");
    assert!(titles(&wf.json(&["task", "list", "--state", "draft"])).is_empty());
}

#[test]
fn a_new_task_is_a_draft_until_it_is_opened_unless_it_is_added_open() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let next = || wf.json(&["status"])["next"].as_str().unwrap().to_string();
    assert!(!next().contains("wf task open"), "{}", next());

    let bundle = wf.json(&["bundle", "add", "--title", "Release"]);
    let bundle = bundle["id"].as_str().unwrap();
    let plain = wf.json(&["task", "add", "--title", "Plain"]);
    let bundled = wf.json(&["task", "add", "--title", "Bundled", "--bundle", bundle]);
    assert_eq!(plain["state"], "draft");
    assert_eq!(bundled["state"], "draft", "a bundle makes no difference");
    assert!(titles(&wf.json(&["task", "list", "--ready"])).is_empty());
    assert!(next().contains("wf task open"), "{}", next());

    wf.json(&["task", "add", "--title", "At once", "--open"]);
    assert_eq!(titles(&wf.json(&["task", "list", "--ready"])), ["At once"]);
    wf.run(&["task", "open", short(plain["id"].as_str().unwrap())]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--state", "draft"])),
        ["Bundled"]
    );
    wf.fail(&["task", "add", "--title", "Both", "--open", "--draft"]);
}

#[test]
fn an_agent_is_removed_and_added_again() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    wf.run(&["agent", "add", "reviewer", "--harness", "claude-code"]);
    assert!(
        wf.run(&["agent", "remove", "coder"])
            .contains("removed agent coder")
    );
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents.as_array().unwrap().len(), 1, "{agents}");
    let error = wf.fail(&["agent", "remove", "coder"]);
    assert!(error.contains("valid: `reviewer`"), "{error}");
    assert!(wf.run(&["log"]).contains("coder removed"));

    wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
    assert_eq!(wf.json(&["agent", "list"]).as_array().unwrap().len(), 2);

    // Its activity tells what was done to it, and by whom.
    wf.run(&["agent", "edit", "coder", "--model", "deep"]);
    let shown = wf.json(&["agent", "show", "@ada/coder"]);
    let activity: Vec<&str> = shown["activity"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["summary"].as_str().unwrap())
        .collect();
    assert_eq!(
        activity,
        [
            "defined it",
            "removed it",
            "defined it again",
            "set the model to deep"
        ]
    );
    let shown = wf.run(&["agent", "show", "coder"]);
    assert!(shown.contains("@ada/coder  opencode · deep"), "{shown}");
    assert!(shown.contains("@ada · set the model to deep"), "{shown}");
    assert!(wf.fail(&["agent", "show", "nobody"]).contains("@ada/coder"));
}

#[test]
fn an_agent_without_a_name_gets_a_free_one() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let first = wf.run(&["agent", "add", "--harness", "claude-code"]);
    let second = wf.run(&["agent", "add", "--harness", "claude-code"]);
    let first = first.trim().strip_prefix("defined agent ").unwrap();
    let second = second.trim().strip_prefix("defined agent ").unwrap();
    assert_ne!(first, second);
    assert!(wf.run(&["agent", "list"]).contains(first));
}

#[test]
fn items_are_listed_by_priority_creation_or_merge() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf.add(&["--title", "Later", "--priority", "P3"]);
    wf.add(&["--title", "Urgent", "--priority", "P0"]);
    wf.add(&["--title", "Soon", "--priority", "P1", "--draft"]);
    let sorted = |order: &str| titles(&wf.json(&["task", "list", "--sort", order]));
    assert_eq!(sorted("priority"), ["Urgent", "Soon", "Later"]);
    assert_eq!(
        titles(&wf.json(&["task", "list"])),
        sorted("priority"),
        "by priority unless asked"
    );
    assert_eq!(sorted("created"), ["Later", "Urgent", "Soon"]);
    // Nothing is merged, so all come by priority.
    assert_eq!(sorted("merged"), ["Urgent", "Soon", "Later"]);
    let by_state = wf.json(&["task", "list", "--group-by", "state", "--sort", "created"]);
    assert_eq!(titles(&by_state[0]["tasks"]), ["Soon"]);
    assert_eq!(titles(&by_state[1]["tasks"]), ["Later", "Urgent"]);
    let listed = wf.run(&["task", "list", "--sort", "created"]);
    assert!(
        listed.find("Later").unwrap() < listed.find("Urgent").unwrap(),
        "{listed}"
    );
}

#[test]
fn items_are_listed_by_state_then_priority_also_within_their_bundle() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let bundle = wf.json(&["bundle", "add", "--title", "Release"]);
    let bundle = bundle["id"].as_str().unwrap();
    let add = |title: &str, priority: &str, more: &[&str]| -> String {
        let args = ["task", "add", "--title", title, "--priority", priority];
        let added = wf.json(&[&args[..], more].concat());
        added["id"].as_str().unwrap().to_owned()
    };
    let in_bundle = ["--bundle", bundle];
    let done = add("Done", "P0", &in_bundle);
    let cancelled = add("Cancelled", "P0", &[]);
    add("Open later", "P3", &["--open", "--bundle", bundle]);
    add("Open soon", "P1", &["--open", "--bundle", bundle]);
    add("Draft", "P3", &[]);
    wf.run(&["task", "done", &done]);
    wf.run(&["task", "cancel", &cancelled]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--sort", "state"])),
        ["Draft", "Open soon", "Open later", "Done", "Cancelled"]
    );
    let by_bundle = wf.json(&["task", "list", "--group-by", "bundle", "--sort", "state"]);
    assert_eq!(
        titles(&by_bundle[0]["tasks"]),
        ["Open soon", "Open later", "Done"]
    );
    assert_eq!(titles(&by_bundle[1]["tasks"]), ["Draft", "Cancelled"]);
}

#[test]
fn the_demo_script_works_end_to_end() {
    let wf = Sandbox::new();

    assert!(wf.fail(&["init"]).contains("--name"));
    assert!(wf.fail(&["init", "-i"]).contains("needs a terminal"));
    let init = wf.json(&["init", "--name", "demo"]);
    assert_eq!(init["handle"], "ada");
    assert_eq!(
        init["harnesses"],
        serde_json::json!(["claude-code", "opencode"])
    );
    assert!(wf.repository.join(".workforce.toml").is_file());
    assert!(
        wf.fail(&["init", "--name", "again"])
            .contains("already belongs")
    );

    assert!(wf.json(&["agent", "list"]).as_array().unwrap().is_empty());
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);

    let task = wf.add(&["--title", "Implement feed sync", "--priority", "P1"]);
    let first = wf.add(&["--title", "Pick a hash for event ids"]);

    let link = |flag: &'static str| ["task", "link", short(&task), flag, short(&first)];
    let not_linked = wf.json(&link("--remove-depends-on"));
    assert_eq!(not_linked["event"], serde_json::Value::Null, "{not_linked}");
    assert_eq!(
        not_linked["message"],
        format!(
            "nothing changed: #{} does not depend on #{}",
            short(&task),
            short(&first)
        )
    );
    assert!(wf.run(&link("--depends-on")).contains("now depends on"));
    let again = wf.json(&link("--depends-on"));
    assert_eq!(again["event"], serde_json::Value::Null, "{again}");
    assert_eq!(
        again["message"],
        format!(
            "nothing changed: #{} depends on #{} already",
            short(&task),
            short(&first)
        )
    );
    let cycle = wf.fail(&["task", "link", short(&first), "--depends-on", short(&task)]);
    assert!(
        cycle.contains(&format!(
            "#{} cannot depend on #{}: that would make a cycle",
            short(&first),
            short(&task)
        )),
        "{cycle}"
    );
    let list = wf.run(&["task", "list"]);
    assert!(
        list.contains("BLOCKING") && list.contains("(open)"),
        "{list}"
    );
    assert_eq!(
        titles(&wf.json(&["task", "list", "--ready"])),
        ["Pick a hash for event ids"]
    );
    let ready = wf.run(&["task", "list", "-r"]);
    assert!(ready.contains("BLOCKING"), "{ready}");
    assert_eq!(
        titles(&wf.json(&["task", "list", "--blocked"])),
        ["Implement feed sync"]
    );
    assert!(titles(&wf.json(&["task", "list", "--stranded"])).is_empty());
    assert_eq!(
        titles(&wf.json(&["task", "list", "--ready", "--blocked"])).len(),
        2
    );

    wf.run(&["task", "cancel", short(&first)]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--stranded"])),
        ["Implement feed sync"]
    );
    assert!(titles(&wf.json(&["task", "list", "--blocked"])).is_empty());
    assert!(wf.run(&["task", "list", "--stranded"]).contains('⚠'));
    let by_readiness = wf.json(&["task", "list", "--group-by", "readiness"]);
    let groups: Vec<&str> = by_readiness
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["group"].as_str().unwrap())
        .collect();
    assert_eq!(groups, ["stranded", "not_open"]);
    assert_eq!(titles(&by_readiness[0]["tasks"]), ["Implement feed sync"]);
    let by_state = wf.run(&["task", "list", "--group-by", "state"]);
    assert!(
        by_state.contains("open (1)") && by_state.contains("cancelled (1)"),
        "{by_state}"
    );
    wf.run(&["task", "open", short(&first)]);

    wf.run(&["task", "done", short(&first)]);
    assert_eq!(
        titles(&wf.json(&["task", "list", "--ready"])),
        ["Implement feed sync"]
    );

    wf.run(&[
        "comment",
        short(&task),
        &format!("see #{}, @coder please keep it small", short(&first)),
    ]);
    let shown = wf.json(&["task", "show", short(&task)]);
    assert_eq!(shown["references"][0]["id"], first);
    assert_eq!(shown["mentions"][0]["label"], "@ada/coder");
    assert_eq!(
        comments(&shown)[0]["text"],
        format!("see #{}, @coder please keep it small", short(&first))
    );
    assert_eq!(
        wf.json(&["task", "show", short(&first)])["referenced_by"][0]["item"],
        task
    );
    let mentions = wf.run(&["mentions", "@coder"]);
    assert!(mentions.contains("Implement feed sync"), "{mentions}");

    wf.run(&["task", "done", short(&task)]);
    wf.run(&[
        "task",
        "edit",
        short(&task),
        "--body",
        "Pull feeds.\n\n- [ ] keep it small",
        "--add-label",
        "sync",
    ]);
    let live = wf.json(&["task", "show", short(&task)]);
    wf.run(&["task", "archive", short(&task)]);
    assert_eq!(
        titles(&wf.json(&["task", "list"])),
        ["Pick a hash for event ids"]
    );
    let with_archived = wf.json(&["task", "list", "--archived"]);
    assert_eq!(titles(&with_archived).len(), 2);
    // An archived task reads as it did before, marked as archived.
    let archived = wf.json(&["task", "show", short(&task)]);
    assert_eq!(archived["archived"], true);
    for field in [
        "title",
        "state",
        "priority",
        "labels",
        "steps",
        "body",
        "depends_on",
        "references",
        "mentions",
        "flags",
    ] {
        assert_eq!(archived[field], live[field], "{field}");
    }
    assert_eq!(comments(&archived), comments(&live));
    let text = wf.run(&["task", "show", short(&task)]);
    assert!(text.contains("(done · archived)"), "{text}");
    assert!(text.contains("Pull feeds."), "{text}");
    assert!(text.contains("please keep it small"), "{text}");

    let log = wf.run(&["log"]);
    assert!(log.contains("events verified"), "{log}");
    let events = wf.json(&["log"]).as_array().unwrap().len();
    // genesis, device profile, one agent, then the items, the edit among them
    assert_eq!(events, 1 + 1 + 1 + 2 + 1 + 1 + 1 + 1 + 1 + 1 + 2);
    assert!(
        wf.json(&["log"])
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event["verified"] == true)
    );

    let before = wf.json(&["task", "list", "--archived"]);
    let status = wf.run(&["status", "--refold"]);
    assert!(status.contains("refolded"), "{status}");
    assert_eq!(wf.json(&["task", "list", "--archived"]), before);
    assert_eq!(wf.json(&["status"])["events"], events);
}

#[test]
fn an_owner_renames_the_workforce_and_everything_shows_the_new_name() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let id = sandbox.json(&["status"])["id"].clone();

    let renamed = sandbox.run(&["rename", "acme"]);
    assert!(
        renamed.contains("renamed the workforce to \"acme\""),
        "{renamed}"
    );
    let status = sandbox.json(&["status"]);
    assert_eq!(status["name"], "acme");
    assert_eq!(status["id"], id);
    assert!(sandbox.run(&["status"]).contains("acme"));
    assert!(sandbox.run(&["log"]).contains("WorkforceRenamed"));
    assert!(sandbox.fail(&["rename", "  "]).contains("needs a name"));

    // Through the daemon, as the other writes.
    let _daemon = sandbox.start_daemon();
    sandbox.run(&["rename", "acme labs"]);
    assert_eq!(sandbox.json(&["status"])["name"], "acme labs");
    let unchanged = sandbox.run(&["rename", "acme labs"]);
    assert!(unchanged.contains("already"), "{unchanged}");

    let fork = sandbox.json(&["fork"]);
    assert_eq!(fork["name"], "acme labs (fork)");
}

#[test]
fn invalid_requests_fail_with_the_specific_reason() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "a task"]);

    assert!(
        wf.fail(&["task", "archive", short(&task)])
            .contains("done or cancelled")
    );
    assert!(
        wf.fail(&["task", "link", short(&task), "--depends-on", short(&task)])
            .contains("itself")
    );
    assert!(
        wf.fail(&["task", "show", "zzzzzz"])
            .contains("matches nothing")
    );
    assert!(wf.fail(&["task", "show", "ab"]).contains("too short"));
    assert!(
        wf.fail(&["mentions", "@ghost"])
            .contains("does not name anyone")
    );
}

#[test]
fn item_edit_by_flags_and_by_editor() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "Old title", "--label", "keep", "--label", "drop"]);

    wf.run(&[
        "task",
        "edit",
        short(&task),
        "--title",
        "New title",
        "--priority",
        "P0",
        "--add-label",
        "fresh",
        "--remove-label",
        "drop",
    ]);
    let shown = wf.json(&["task", "show", short(&task)]);
    assert_eq!(shown["title"], "New title");
    assert_eq!(shown["priority"], "P0");
    assert_eq!(shown["labels"], serde_json::json!(["fresh", "keep"]));

    let editor = wf.bin.join("fake-editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\n/usr/bin/sed -i.bak -e 's/^title = .*/title = \"Edited in editor\"/' \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = wf
        .command(&["task", "edit", short(&task), "--edit"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let shown = wf.json(&["task", "show", short(&task)]);
    assert_eq!(shown["title"], "Edited in editor");
    assert_eq!(shown["priority"], "P0");
    let activity = shown["activity"].as_array().unwrap();
    assert!(activity.iter().any(|entry| {
        entry["summary"]
            .as_str()
            .unwrap()
            .contains("renamed it to \"New title\"")
    }));

    let remover = wf.bin.join("priority-remover");
    std::fs::write(
        &remover,
        "#!/bin/sh\n/usr/bin/sed -i.bak -e '/^priority = /d' \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&remover, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = wf
        .command(&["task", "edit", short(&task), "--edit"])
        .env("EDITOR", &remover)
        .env("VISUAL", &remover)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("needs a priority"));

    assert!(
        wf.run(&["task", "edit", short(&task), "--title", "Edited in editor"])
            .contains("nothing changed")
    );
}

#[test]
fn agents_and_policy() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf.run(&[
        "agent",
        "add",
        "reviewer",
        "--harness",
        "codex",
        "--capability",
        "rust",
        "--role",
        "supervise",
        "--role",
        "review",
    ]);
    assert!(
        wf.fail(&["agent", "add", "reviewer", "--harness", "codex"])
            .contains("already exists")
    );
    wf.run(&["agent", "edit", "reviewer", "--model", "big"]);
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(
        agents[0]["roles"],
        serde_json::json!(["review", "supervise"])
    );
    wf.run(&["agent", "edit", "reviewer", "--role", "diagnose"]);
    let shown = wf.run(&["agent", "show", "reviewer"]);
    assert!(shown.contains("takes diagnose · can rust"), "{shown}");
    assert!(shown.contains("set its roles to diagnose"), "{shown}");
    assert!(
        wf.fail(&["agent", "edit", "reviewer", "--role", "cook"])
            .contains("one of work, review, supervise, diagnose")
    );
    wf.run(&["agent", "add", "coder", "--harness", "codex"]);
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents[0]["id"], "@ada/coder");
    assert_eq!(
        agents[0]["roles"],
        serde_json::json!(["work", "review", "diagnose"])
    );
    wf.run(&["agent", "remove", "coder"]);
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents[0]["id"], "@ada/reviewer");
    assert_eq!(agents[0]["model"], "big");
    assert_eq!(agents[0]["capabilities"], serde_json::json!(["rust"]));
    assert_eq!(agents[0]["start"], "manual");
    assert_eq!(agents[0]["permissions"], "allow");
    wf.run(&[
        "agent",
        "edit",
        "reviewer",
        "--start",
        "auto",
        "--park-timeout",
        "30m",
        "--max-duration",
        "1h",
    ]);
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents[0]["model"], "big");
    assert_eq!(agents[0]["start"], "auto");
    assert_eq!(agents[0]["permissions"], "allow");
    assert_eq!(agents[0]["park_timeout"], "30m");
    assert_eq!(agents[0]["max_duration"], "1h");
    assert!(
        wf.fail(&["agent", "edit", "ghost", "--model", "x"])
            .contains("no agent")
    );

    let policy = wf.run(&["policy", "show"]);
    assert!(policy.contains("[tasks]"));
    let file = wf.repository.join("policy.toml");
    let custom = policy.replace("review = \"manual\"", "review = \"none\"");
    std::fs::write(&file, &custom).unwrap();
    wf.run(&["policy", "apply", file.to_str().unwrap()]);
    let crash = wf.add(&["--title", "crash"]);
    assert_eq!(wf.json(&["task", "show", short(&crash)])["review"], "none");

    let old = format!("{policy}\n[types.task]\ninitial = \"open\"\nstates = [\"open\"]\n");
    std::fs::write(&file, old).unwrap();
    assert!(
        wf.fail(&["policy", "apply", file.to_str().unwrap()])
            .contains("`[types]` is gone")
    );

    for (typo, refused) in [
        (
            format!("{policy}\n[lanes.default]\n"),
            "`wf agent edit <agent> --role <role>`",
        ),
        (
            format!("{policy}\n[claim]\nlease = \"5m\"\n"),
            "`claim`; did you mean `claims`?",
        ),
        (
            policy.replace("target = \"main\"", "target = \"--force\""),
            "`--force` is no branch name",
        ),
    ] {
        std::fs::write(&file, typo).unwrap();
        let error = wf.fail(&["policy", "apply", file.to_str().unwrap()]);
        assert!(error.contains(refused), "{error}");
    }
    assert!(wf.run(&["policy", "show"]).contains("review = \"none\""));
}

#[test]
fn plain_wf_without_a_terminal_prints_the_help() {
    let wf = Sandbox::new();
    let help = wf.fail(&[]);
    assert!(help.contains("Usage:"), "{help}");
    assert!(help.contains("opens the dashboard"), "{help}");
    assert!(wf.fail(&["--open", "x"]).contains("needs a terminal"));
}

#[test]
fn daemon_log_without_a_terminal_prints_the_log() {
    let wf = Sandbox::new();
    assert!(wf.fail(&["daemon", "log"]).contains("no daemon log yet"));
    let log = "first line\nsecond line\n";
    std::fs::create_dir_all(wf.data.join("workforce")).unwrap();
    std::fs::write(wf.data.join("workforce/daemon.log"), log).unwrap();
    assert_eq!(wf.run(&["daemon", "log"]), log);
}

#[test]
fn open_opens_the_dashboard_and_takes_no_command() {
    let wf = Sandbox::new();
    assert!(
        wf.fail(&["--open", "x", "task", "list"])
            .contains("takes no command")
    );
    assert!(wf.fail(&["task", "list", "--open", "x"]).contains("--open"));
}

#[test]
fn log_with_an_id_prints_only_the_events_of_that_task_or_bundle() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let shown = wf.add(&["--title", "Shown"]);
    wf.add(&["--title", "Hidden"]);
    wf.run(&["comment", &shown, "on the shown item"]);
    let events = wf.json(&["log", &shown]).clone();
    let summaries: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["summary"].as_str().unwrap())
        .collect();
    assert_eq!(summaries.len(), 2, "{summaries:?}");
    assert!(summaries[0].contains("Shown"), "{summaries:?}");
    assert!(summaries[1].contains("commented"), "{summaries:?}");
    assert!(!wf.run(&["log", &shown]).contains("Hidden"));

    let bundle = wf.json(&["bundle", "add", "--title", "Release"]);
    let bundle = short(bundle["id"].as_str().unwrap()).to_owned();
    let log = wf.run(&["log", &bundle]);
    assert!(log.contains("Release"), "{log}");
    assert!(!log.contains("Shown"), "{log}");
}

#[test]
fn commands_outside_a_workforce_explain_what_to_do() {
    let wf = Sandbox::new();
    assert!(wf.fail(&["task", "list"]).contains("wf init"));
}

#[test]
fn item_add_opens_the_editor_on_request_and_asks_for_a_title_otherwise() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let untitled = wf.fail(&["task", "add"]);
    assert!(untitled.contains("missing --title\n"), "{untitled}");
    assert!(untitled.contains("run at a terminal"), "{untitled}");

    let editor = wf.bin.join("fake-editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\n/usr/bin/sed -i.bak -e 's/^title = .*/title = \"From the editor\"/' \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = wf
        .command(&["task", "add", "--edit", "--json"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let created: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(created["data"]["title"], "From the editor");
    assert_eq!(created["data"]["priority"], "P2");
}

#[test]
fn comments_need_text_or_the_editor() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "a task"]);
    assert!(
        wf.fail(&["comment", short(&task)])
            .contains("the comment is empty")
    );

    let editor = wf.bin.join("fake-editor");
    std::fs::write(
        &editor,
        "#!/bin/sh\necho 'written in the editor' >> \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = wf
        .command(&["comment", short(&task), "--edit", "start:"])
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let shown = wf.json(&["task", "show", short(&task)]);
    assert!(shown.to_string().contains("written in the editor"));
}

#[test]
fn blockers_and_change_requests_stay_open_until_a_comment_resolves_them() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "a task"]);
    let comment = |args: &[&str]| {
        let mut all = vec!["comment", short(&task)];
        all.extend_from_slice(args);
        wf.json(&all)["event"].as_str().unwrap().to_string()
    };
    let blocker = comment(&["Which crate?", "--block"]);
    comment(&["Handle empty input", "--request-change"]);
    comment(&["Also negative numbers", "--request-change"]);
    comment(&["Just a remark"]);

    let open = |shown: &Value| -> Vec<String> {
        shown["open"]
            .as_array()
            .unwrap()
            .iter()
            .map(|comment| comment["kind"].as_str().unwrap().to_string())
            .collect()
    };
    let shown = wf.json(&["task", "show", short(&task)]);
    assert_eq!(
        open(&shown),
        ["blocker", "change_request", "change_request"],
        "{shown}"
    );
    let printed = wf.run(&["task", "show", short(&task)]);
    assert!(printed.contains("3 open:"), "{printed}");
    assert!(printed.contains("⧗ blocker"), "{printed}");

    comment(&["Use humantime", "--resolve", &blocker[..4]]);
    assert_eq!(
        open(&wf.json(&["task", "show", short(&task)])),
        ["change_request", "change_request"]
    );
    assert!(
        wf.fail(&["comment", short(&task), "again", "--resolve", &blocker[..4]])
            .contains("resolved already")
    );
    assert!(
        wf.fail(&["comment", short(&task), "--resolve-blockers"])
            .contains("no open blockers")
    );

    comment(&["--resolve-change-requests"]);
    let shown = wf.json(&["task", "show", short(&task)]);
    assert!(open(&shown).is_empty(), "{shown}");
    let resolving = comments(&shown).as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        resolving["resolves"].as_array().unwrap().len(),
        2,
        "{resolving}"
    );
}

#[test]
fn missing_items_and_states_are_errors_without_a_terminal() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "a task"]);
    for args in [
        &["task", "show"][..],
        &["task", "edit"],
        &["task", "open"],
        &["task", "done"],
        &["task", "cancel"],
        &["task", "archive"],
        &["task", "unarchive"],
        &["task", "link", "--depends-on", short(&task)],
        &["comment"],
    ] {
        assert!(
            wf.fail(args).contains("missing task\n\n  pass a task id"),
            "{args:?}"
        );
    }
    assert!(
        wf.fail(&["task", "link", short(&task)])
            .contains("missing link")
    );
}

#[test]
fn invite_device_prints_a_code_that_names_this_machine() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let invite = sandbox.json(&["invite", "device", "--expires", "1h"]);
    let code = invite["code"].as_str().unwrap();
    assert!(code.starts_with("wfi2"), "{code}");
    let log = sandbox.run(&["log"]);
    assert!(log.contains("InviteCreated"), "{log}");

    let parsed: wf_core::invite::InviteCode = code.parse().unwrap();
    let status = sandbox.json(&["status"]);
    assert_eq!(parsed.workforce.to_string(), status["id"].as_str().unwrap());
    assert_eq!(parsed.bootstrap.len(), 1);
}

#[test]
fn invite_member_prints_a_code_for_a_handle_nobody_has() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let invite = sandbox.json(&["invite", "member", "@bob", "--expires", "1h"]);
    let code = invite["code"].as_str().unwrap();
    let parsed: wf_core::invite::InviteCode = code.parse().unwrap();
    assert_eq!(parsed.bootstrap.len(), 1);
    let log = sandbox.json(&["log"]);
    let summaries: Vec<&str> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["summary"].as_str().unwrap())
        .collect();
    assert!(
        summaries.contains(&"member invite for @bob"),
        "{summaries:?}"
    );
    let text = sandbox.run(&["invite", "member", "carol"]);
    assert!(
        text.contains(
            "@carol will be able to read all code, every transcript and work not committed yet"
        ),
        "{text}"
    );
    let device = sandbox.run(&["invite", "device"]);
    assert!(!device.contains("will be able to read"), "{device}");
    assert!(text.contains("on @carol's machine"), "{text}");

    let own = sandbox.fail(&["invite", "member", "ada"]);
    assert!(own.contains("@ada is taken"), "{own}");
    let open = sandbox.fail(&["invite", "member", "bob"]);
    assert!(open.contains("@bob is taken"), "{open}");
    let invalid = sandbox.fail(&["invite", "member", "Bob"]);
    assert!(invalid.contains("handle"), "{invalid}");
}

#[test]
fn join_refuses_bad_codes_and_missing_names() {
    let sandbox = Sandbox::new();
    let error = sandbox.fail(&["join", "not-a-code", "--name", "vm"]);
    assert!(error.contains("invite code"), "{error}");
    sandbox.run(&["init", "--name", "demo"]);
    let code = sandbox.json(&["invite", "device"])["code"]
        .as_str()
        .unwrap()
        .to_string();
    let error = sandbox.fail(&["join", &code]);
    assert!(error.contains("--name"), "{error}");

    let new_machine = Sandbox::new();
    let last = if code.ends_with('a') { 'b' } else { 'a' };
    let mistyped = format!("{}{last}", &code[..code.len() - 1]);
    let error = new_machine.fail(&["join", &mistyped, "--name", "vm"]);
    assert!(error.contains("mistyped"), "{error}");
    assert!(!new_machine.repository.join(".workforce.toml").exists());
}

/// A workforce file as a merge conflict leaves it.
const CONFLICTED_WORKFORCE_FILE: &str =
    "<<<<<<< HEAD\nid = \"a\"\n=======\nid = \"b\"\n>>>>>>> theirs\n";

#[test]
fn init_and_join_fail_on_a_workforce_file_they_cannot_read() {
    let owner = Sandbox::new();
    owner.run(&["init", "--name", "demo"]);
    let code = owner.json(&["invite", "device"])["code"]
        .as_str()
        .unwrap()
        .to_string();

    for args in [
        ["init", "--name", "demo"].as_slice(),
        &["join", &code, "--name", "vm"],
    ] {
        // In the current directory, and in a parent of it.
        for directory in [".", ".."] {
            let machine = Sandbox::new();
            let workforce_file = machine.repository.join(directory).join(".workforce.toml");
            std::fs::write(&workforce_file, CONFLICTED_WORKFORCE_FILE).unwrap();
            let error = machine.fail(args);
            assert!(error.contains("not a valid workforce file"), "{error}");
            assert_eq!(
                std::fs::read_to_string(&workforce_file).unwrap(),
                CONFLICTED_WORKFORCE_FILE
            );
            if directory == ".." {
                assert!(!machine.repository.join(".workforce.toml").exists());
            }
            assert!(!machine.data.join("workforce").exists(), "wf {args:?}");
        }
    }
}

#[test]
fn devices_and_members_are_listed_and_editable() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);

    let devices = sandbox.json(&["device", "list"]);
    let devices = devices.as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["name"], "laptop");
    assert_eq!(devices[0]["presence"], "this_device");
    assert_eq!(devices[0]["principal"], "@ada");

    sandbox.run(&[
        "device",
        "edit",
        "--name",
        "work-laptop",
        "--max-sessions",
        "3",
        "--agent",
        "coder=2",
    ]);
    let devices = sandbox.json(&["device", "list"]);
    assert_eq!(devices[0]["name"], "work-laptop");
    assert_eq!(devices[0]["max_sessions"], 3);
    assert_eq!(devices[0]["agents"]["coder"], 2);
    let text = sandbox.run(&["device", "list"]);
    assert!(text.contains("work-laptop (this)"), "{text}");

    let members = sandbox.json(&["members"]);
    assert_eq!(members[0]["handle"], "@ada");
    assert_eq!(members[0]["role"], "founder");
    assert_eq!(members[0]["devices"][0], "work-laptop");

    let error = sandbox.fail(&["owner", "add", "@bob"]);
    assert!(error.contains("there is no member @bob"), "{error}");
    let error = sandbox.fail(&["owner", "remove", "@ada"]);
    assert!(error.contains("whose role does not change"), "{error}");

    let error = sandbox.fail(&["device", "edit"]);
    assert!(error.contains("nothing to change"), "{error}");

    let hardware = |given: &str| {
        sandbox.run(&["device", "edit", "--hardware", given]);
        sandbox.json(&["device", "list"])[0]["hardware"].clone()
    };
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    assert_eq!(hardware("github"), format!("arch:{arch}, os:{os}, github"));
    assert_eq!(hardware("gpu"), format!("arch:{arch}, os:{os}, gpu"));
    assert_eq!(
        hardware("gpu, os:plan9"),
        format!("arch:{arch}, gpu, os:plan9")
    );
}

struct RunningDaemon {
    child: std::process::Child,
}

impl Sandbox {
    fn start_daemon(&self) -> RunningDaemon {
        RunningDaemon::start(
            self.command(&["daemon", "run", "--no-network"]),
            &self.root.path().join("run/workforce/daemon.sock"),
        )
    }
}

impl RunningDaemon {
    /// Runs `command`, a `wf daemon run`, until it serves on `socket`. One that does not is
    /// stopped as the test fails.
    fn start(mut command: std::process::Command, socket: &std::path::Path) -> Self {
        let daemon = RunningDaemon {
            child: command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        };
        for _ in 0..200 {
            if std::os::unix::net::UnixStream::connect(socket).is_ok() {
                return daemon;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the daemon did not start");
    }

    fn stop(self) {
        drop(self);
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_cli_gives_the_same_output_through_the_daemon_as_through_the_store() {
    let sandbox = Sandbox::new();
    // With a commit, so that the target is there: the daemon alone knows when one is missing.
    wf_vcs::testing::init_repository(&sandbox.repository);
    sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
    sandbox.add(&["--title", "Written before the daemon", "--priority", "P1"]);

    let daemon = sandbox.start_daemon();
    let through_daemon =
        sandbox.add(&["--title", "Written through the daemon", "--priority", "P2"]);
    let list = sandbox.json(&["task", "list"]);
    let status = sandbox.json(&["status"]);
    let item = sandbox.json(&["task", "show", short(&through_daemon)]);
    let log = sandbox.json(&["log"]);
    let devices = sandbox.json(&["device", "list"]);
    daemon.stop();

    assert_eq!(sandbox.json(&["task", "list"]), list);
    // Only whether the daemon answered differs.
    let without_daemon = |mut status: serde_json::Value| {
        status["daemon"].take();
        status["next"].take();
        status
    };
    assert_eq!(status["daemon"], true);
    assert_eq!(
        without_daemon(sandbox.json(&["status"])),
        without_daemon(status)
    );
    // The item's time runs to now, so it is not the same a moment later.
    let without_time = |mut item: serde_json::Value| {
        item["stats"]["time"].take();
        item
    };
    assert_eq!(
        without_time(sandbox.json(&["task", "show", short(&through_daemon)])),
        without_time(item)
    );
    assert_eq!(sandbox.json(&["log"]), log);
    assert_eq!(sandbox.json(&["device", "list"]), devices);
    assert_eq!(list.as_array().unwrap().len(), 2);
}

/// What the dashboard relies on: a workspace whose daemon restarted fails on the dead
/// connection, and reads again once it connects again.
#[test]
fn a_workspace_reads_again_after_it_reconnects_to_a_restarted_daemon() {
    use wf_cli::workspace::{Workspace, connection_broke};
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    // Without a runtime directory, which the sandbox removed from this process, the workspace
    // here and `wf` both find the daemon's socket in the data directory.
    let without_runtime_directory = |args: &[&str]| {
        let mut command = sandbox.command(args);
        command.env_remove("XDG_RUNTIME_DIR");
        command
    };
    let data = wf_daemon::DataDir::new(sandbox.data.join("workforce"));
    let socket = data.daemon_socket();
    let daemon_run = || without_runtime_directory(&["daemon", "run", "--no-network"]);
    let first = RunningDaemon::start(daemon_run(), &socket);
    let mut workspace = Workspace::open(data, &sandbox.repository, false).unwrap();
    let known = workspace.events().unwrap().len() as u64;
    first.stop();
    let error = workspace.events_since(known).unwrap_err();
    assert!(connection_broke(&error), "{error:#}");
    let _second = RunningDaemon::start(daemon_run(), &socket);
    workspace.reconnect().unwrap();
    let added = common::output(&mut without_runtime_directory(&[
        "task",
        "add",
        "--title",
        "Written after the restart",
    ]));
    assert!(added.status.success(), "{added:?}");
    assert_eq!(workspace.events_since(known).unwrap().len(), 1);
}

#[test]
fn a_second_daemon_is_refused() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let daemon = sandbox.start_daemon();
    let error = sandbox.fail(&["daemon", "run", "--no-network"]);
    assert!(error.contains("already listening"), "{error}");
    daemon.stop();
}

#[test]
fn several_tasks_are_cancelled_at_once() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let first = wf.add(&["--title", "one"]);
    let second = wf.add(&["--title", "two"]);
    let both = ["task", "cancel", short(&first), short(&second)];
    let cancelled = wf.run(&both);
    assert_eq!(
        cancelled,
        format!("cancelled #{} #{}\n", short(&first), short(&second))
    );
    let again = wf.json(&both);
    assert_eq!(again["unchanged"], serde_json::json!([first, second]));
}

#[test]
fn an_import_without_the_parents_of_its_events_says_so_and_fails() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let id = sandbox.json(&["status"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    sandbox.add(&["--title", "Left out"]);
    sandbox.add(&["--title", "First to wait"]);
    sandbox.add(&["--title", "Second to wait"]);
    let export = sandbox.run(&["export"]);
    let lines: Vec<&str> = export.lines().collect();
    let left_out = lines.len() - 3;
    let kept: Vec<&str> = [&lines[..left_out], &lines[left_out + 1..]].concat();
    let part = sandbox.root.path().join("part.jsonl");
    std::fs::write(&part, kept.join("\n")).unwrap();
    let store = sandbox.data.join("workforce").join(&id).join("store.redb");
    std::fs::rename(&store, store.with_extension("lost")).unwrap();

    let import = |file: &std::path::Path| {
        let args = ["import", file.to_str().unwrap(), "--json"];
        let output = sandbox.command(&args).output().unwrap();
        let printed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.success(), printed["data"].clone())
    };
    // A second import of the same file adds nothing, and they still wait.
    for applied in [left_out, 0] {
        let (succeeded, imported) = import(&part);
        assert!(!succeeded, "{imported}");
        assert_eq!(imported["applied"], applied, "{imported}");
        assert_eq!(imported["waiting"], 2, "{imported}");
    }
    let error = sandbox.fail(&["import", part.to_str().unwrap()]);
    assert!(
        error.contains("2 events wait for events they follow"),
        "{error}"
    );

    let whole = sandbox.root.path().join("whole.jsonl");
    std::fs::write(&whole, &export).unwrap();
    let (succeeded, imported) = import(&whole);
    assert!(succeeded, "{imported}");
    assert_eq!(imported["waiting"], 0, "{imported}");
}

#[test]
fn init_outside_a_git_repository_warns_that_agents_have_no_code() {
    let sandbox = Sandbox::new();
    let output = sandbox
        .command(&["init", "--name", "demo"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let warning = String::from_utf8(output.stderr).unwrap();
    assert!(warning.contains("not in a git repository"), "{warning}");
}

#[test]
fn the_version_names_the_commit() {
    let version = Sandbox::new().run(&["--version"]);
    let commit = version
        .trim()
        .strip_prefix(concat!("wf ", env!("CARGO_PKG_VERSION"), " ("))
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("no commit in {version}"));
    assert!(
        commit.len() >= 7
            && commit
                .chars()
                .all(|character| character.is_ascii_hexdigit()),
        "{version}"
    );
}

#[test]
fn an_export_restores_a_store_that_was_lost() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let item = sandbox.add(&["--title", "Keep me", "--priority", "P1"]);
    sandbox.run(&["comment", short(&item), "worth keeping"]);
    let list = sandbox.json(&["task", "list"]);
    let log = sandbox.json(&["log"]);

    let export = sandbox.run(&["export"]);
    let lines: Vec<serde_json::Value> = export
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), log.as_array().unwrap().len());
    assert_eq!(lines[0]["kind"], "Genesis");
    assert!(
        lines
            .iter()
            .any(|line| line["content"]["body"]["title"] == "Keep me"),
        "{export}"
    );
    let file = sandbox.root.path().join("export.jsonl");
    std::fs::write(&file, &export).unwrap();

    let id = sandbox.json(&["status"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let store = sandbox.data.join("workforce").join(&id).join("store.redb");
    std::fs::rename(&store, store.with_extension("lost")).unwrap();
    let imported = sandbox.json(&["import", file.to_str().unwrap()]);
    assert_eq!(imported["applied"], lines.len(), "{imported}");
    assert_eq!(sandbox.json(&["task", "list"]), list);
    assert_eq!(sandbox.json(&["log"]), log);

    let again = sandbox.json(&["import", file.to_str().unwrap()]);
    assert_eq!(again["applied"], 0, "{again}");
}

#[test]
fn the_daemon_starts_in_the_background_and_stops() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let text = sandbox.run(&["status"]);
    assert!(text.contains("daemon: stopped"), "{text}");
    let stopped = sandbox.json(&["daemon", "status"]);
    assert_eq!(stopped["running"], false);
    assert!(
        sandbox
            .run(&["daemon", "status"])
            .contains("wf daemon start")
    );

    let started = sandbox.json(&["daemon", "start", "--no-network"]);
    let _guard = BackgroundDaemon(&sandbox);
    assert_eq!(started["running"], true);
    assert!(started["pid"].as_u64().is_some(), "{started}");
    let error = sandbox.fail(&["daemon", "start", "--no-network"]);
    assert!(error.contains("already runs"), "{error}");
    sandbox.add(&["--title", "Written through the daemon"]);

    let elsewhere = sandbox.root.path().join("elsewhere");
    std::fs::create_dir_all(&elsewhere).unwrap();
    // The daemon founds a workforce while it runs, and serves it at once.
    let in_elsewhere = |args: &[&str]| {
        let output = common::output(sandbox.command(args).current_dir(&elsewhere));
        assert!(
            output.status.success(),
            "wf {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        value["data"].clone()
    };
    let second = in_elsewhere(&["init", "--name", "second", "--json"]);
    assert_eq!(second["name"], "second");
    in_elsewhere(&[
        "task",
        "add",
        "--title",
        "In the second workforce",
        "--json",
    ]);
    let items = in_elsewhere(&["task", "list", "--json"]);
    let titles: Vec<_> = items
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["In the second workforce"]);
    let error = sandbox.fail(&["status", "--refold"]);
    assert!(error.contains("wf daemon stop"), "{error}");

    // A pid file left by a crash names some other process; stop signals the daemon's own.
    let pid_file =
        std::path::Path::new(started["log"].as_str().unwrap()).with_file_name("daemon.pid");
    std::fs::write(&pid_file, std::process::id().to_string()).unwrap();
    assert_eq!(sandbox.json(&["daemon", "status"])["pid"], started["pid"]);
    let after = sandbox.json(&["daemon", "stop"]);
    assert_eq!(after["running"], false);
    let log = std::fs::read_to_string(started["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("the daemon runs"), "{log}");
    assert!(log.contains("the daemon stops"), "{log}");
    assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 1);
}

#[test]
fn a_machine_config_that_cannot_be_read_is_refused_before_the_daemon_stops() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _guard = BackgroundDaemon(&sandbox);
    let running = sandbox.json(&["daemon", "start", "--no-network"]);

    let config = sandbox.root.path().join("config/workforce");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        "[sandbox]\nkind = \"off\"\nallow_wrte = []\n",
    )
    .unwrap();
    for command in ["restart", "start"] {
        let error = sandbox.fail(&["daemon", command, "--no-network"]);
        assert!(
            error.contains("config.toml:3: unknown field `allow_wrte`"),
            "{command}: {error}"
        );
        assert_eq!(error.matches("allow_wrte").count(), 1, "said once: {error}");
    }
    let status = sandbox.json(&["daemon", "status"]);
    assert_eq!(
        status["pid"], running["pid"],
        "the daemon runs on: {status}"
    );

    std::fs::write(config.join("config.toml"), "[sandbox]\nkind = \"off\"\n").unwrap();
    let restarted = sandbox.json(&["daemon", "restart", "--no-network"]);
    assert_ne!(restarted["pid"], running["pid"]);
    sandbox.json(&["daemon", "stop"]);
}

#[test]
fn restarting_replaces_a_running_daemon_and_starts_one_when_none_runs() {
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    let _guard = BackgroundDaemon(&sandbox);

    let first = sandbox.json(&["daemon", "restart", "--no-network"]);
    assert_eq!(first["running"], true);
    let first_pid = first["pid"].as_u64().unwrap();
    sandbox.add(&["--title", "Written through the old daemon"]);

    let second = sandbox.json(&["daemon", "restart", "--no-network"]);
    assert_eq!(second["running"], true);
    assert_ne!(second["pid"].as_u64().unwrap(), first_pid);
    sandbox.add(&["--title", "Written through the new daemon"]);
    assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 2);

    let log = std::fs::read_to_string(second["log"].as_str().unwrap()).unwrap();
    assert_eq!(log.matches("the daemon runs").count(), 2, "{log}");
    assert!(log.contains("the daemon stops"), "{log}");
    sandbox.json(&["daemon", "stop"]);
}

#[test]
fn the_network_stays_off_until_another_device_may_join() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run(&["init", "--name", "demo"]);
    sandbox.add(&["--title", "Only on this machine"]);
    let started = sandbox.json(&["daemon", "start", "--no-network"]);
    let _guard = BackgroundDaemon(&sandbox);
    let log_path = std::path::PathBuf::from(started["log"].as_str().unwrap());
    let log = || std::fs::read_to_string(&log_path).unwrap();
    for _ in 0..100 {
        if log().contains("stays offline until another device may join") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(log().contains("stays offline"), "{}", log());
    assert!(!log().contains("the network is on"), "{}", log());

    sandbox.run(&["invite", "device"]);
    for _ in 0..100 {
        if log().contains("the network is on") {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the network did not start for the invite: {}", log());
}

mod forking {
    use super::*;
    use wf_core::event::{
        DeviceBound, DeviceProfile, EventBody, ForkAnnounced, InviteCreated, InviteKind,
    };
    use wf_core::identity::{Actor, DeviceSigner, InviteSigner, PrincipalSigner, Signed};
    use wf_store::{RedbStore, Replica};

    fn read_key(path: &std::path::Path) -> [u8; 32] {
        let text = std::fs::read_to_string(path).unwrap();
        let bytes = data_encoding::HEXLOWER
            .decode(text.trim().as_bytes())
            .unwrap();
        bytes.try_into().unwrap()
    }

    /// Binds a second device named `name` by writing the events a join would, straight into the
    /// store of the sandbox.
    fn bind_second_device(sandbox: &Sandbox, name: &str) -> DeviceSigner {
        let id = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let keys = sandbox.data.join("workforce/keys");
        let principal = PrincipalSigner::from_bytes(&read_key(
            &sandbox
                .data
                .join("workforce")
                .join(&id)
                .join("principal.key"),
        ))
        .unwrap();
        let device = DeviceSigner::from_bytes(&read_key(&keys.join("device.key"))).unwrap();
        let second = DeviceSigner::generate(rand::random());
        let store = sandbox.data.join("workforce").join(&id).join("store.redb");
        let mut replica =
            Replica::open(RedbStore::open(store).unwrap(), id.parse().unwrap()).unwrap();
        let workforce = replica.state().workforce_id().unwrap();
        let actor = Actor::Principal(principal.key());
        let secret = InviteSigner::generate(rand::random());
        let invite = replica
            .author(
                &device,
                actor.clone(),
                wf_store::now_ms(),
                EventBody::InviteCreated(
                    Signed::sign(
                        &principal,
                        Some(workforce),
                        InviteCreated {
                            kind: InviteKind::Device,
                            invite: secret.key(),
                            expires_ms: u64::MAX / 2,
                        },
                    )
                    .unwrap(),
                ),
            )
            .unwrap();
        let proof = secret.prove(workforce, invite.id(), second.key()).unwrap();
        replica
            .author(
                &second,
                actor.clone(),
                wf_store::now_ms(),
                EventBody::DeviceBound(DeviceBound {
                    invite: invite.id(),
                    proof,
                }),
            )
            .unwrap();
        replica
            .author(
                &second,
                actor,
                wf_store::now_ms(),
                EventBody::DeviceProfile(DeviceProfile {
                    name: name.into(),
                    hardware: "test".into(),
                    agents: Default::default(),
                    max_sessions: 1,
                }),
            )
            .unwrap();
        second
    }

    fn workforce_file(sandbox: &Sandbox) -> String {
        std::fs::read_to_string(sandbox.repository.join(".workforce.toml")).unwrap()
    }

    #[test]
    fn a_fork_without_a_lost_device_keeps_every_item_and_is_announced() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
        sandbox.add(&["--title", "Try sync", "--priority", "P1"]);
        let parent_file = workforce_file(&sandbox);
        let parent = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();

        let fork = sandbox.json(&["fork", "--name", "demo v2"]);
        let child = fork["workforce"].as_str().unwrap().to_string();
        assert_ne!(child, parent);
        assert_eq!(fork["announced"], true);
        assert!(workforce_file(&sandbox).contains(&child));

        let status = sandbox.json(&["status"]);
        assert_eq!(status["name"], "demo v2");
        assert_eq!(status["forked_from"], parent.as_str());
        let items = sandbox.json(&["task", "list"]);
        assert_eq!(items.as_array().unwrap().len(), 1);
        assert_eq!(items[0]["title"], "Try sync");
        let list = sandbox.json(&["fork", "list"]);
        assert_eq!(list["parent"]["workforce"], parent.as_str());

        // Writing on in the fork continues the history.
        sandbox.add(&["--title", "After the fork", "--priority", "P2"]);
        assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 2);

        // The parent knows about the fork, and stays as it was.
        std::fs::write(sandbox.repository.join(".workforce.toml"), parent_file).unwrap();
        let status = sandbox.run(&["status"]);
        assert!(
            status.contains(&format!("wf fork accept {child}")),
            "{status}"
        );
        assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 1);
        let list = sandbox.json(&["fork", "list"]);
        assert_eq!(list["forks"][0]["workforce"], child.as_str());

        // Forking says what is left to do in the checkout.
        let forked = sandbox.run(&["fork", "--name", "demo v3"]);
        assert!(
            forked.contains("`.workforce.toml` now names the fork: commit it"),
            "{forked}"
        );
    }

    #[test]
    fn a_member_left_out_of_a_fork_is_told_so_and_not_to_follow_it() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo", "--handle", "ada"]);
        let id = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let directory = sandbox.data.join("workforce").join(&id);
        let principal =
            PrincipalSigner::from_bytes(&read_key(&directory.join("principal.key"))).unwrap();
        let device =
            DeviceSigner::from_bytes(&read_key(&sandbox.data.join("workforce/keys/device.key")))
                .unwrap();
        let child = wf_core::id::WorkforceId::from(wf_core::id::EventId::of(b"child"));
        let other = PrincipalSigner::generate(rand::random());
        let mut replica = Replica::open(
            RedbStore::open(directory.join("store.redb")).unwrap(),
            id.parse().unwrap(),
        )
        .unwrap();
        let announced = Signed::sign(
            &principal,
            Some(id.parse().unwrap()),
            ForkAnnounced {
                to: child,
                members: vec![other.key()],
            },
        )
        .unwrap();
        replica
            .author(
                &device,
                Actor::Principal(principal.key()),
                wf_store::now_ms(),
                EventBody::ForkAnnounced(announced),
            )
            .unwrap();
        drop(replica);

        let status = sandbox.run(&["status"]);
        assert!(status.contains("left you out"), "{status}");
        assert!(!status.contains("wf fork accept"), "{status}");
        let before = workforce_file(&sandbox);
        let error = sandbox.fail(&["fork", "accept", &child.to_string()]);
        assert!(error.contains("@ada left you out of the fork"), "{error}");
        assert_eq!(workforce_file(&sandbox), before);
    }

    #[test]
    fn the_daemon_founds_the_fork_and_the_history_keeps_its_edits() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo"]);
        let item = sandbox.add(&["--title", "Original", "--priority", "P1"]);
        sandbox.run(&["task", "edit", short(&item), "--title", "Renamed"]);
        sandbox.run(&["comment", short(&item), "A note"]);

        let daemon = sandbox.start_daemon();
        let fork = sandbox.json(&["fork"]);
        let child = fork["workforce"].as_str().unwrap().to_string();
        let through_daemon = sandbox.json(&["task", "show", short(&item)]);
        assert_eq!(through_daemon["title"], "Renamed");
        assert_eq!(comments(&through_daemon).as_array().unwrap().len(), 1);
        sandbox.add(&["--title", "After the fork", "--priority", "P2"]);
        let log = sandbox.json(&["log"]);
        let unverified = log
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["verified"] != true)
            .count();
        assert_eq!(unverified, 0, "{log}");
        daemon.stop();
        assert_eq!(sandbox.json(&["log"]), log, "the same through the store");

        // The same through the store of the fork, which the daemon had created.
        assert_eq!(sandbox.json(&["status"])["id"], child.as_str());
        let from_store = sandbox.json(&["task", "show", short(&item)]);
        assert_eq!(from_store["title"], "Renamed");
        assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 2);
    }

    #[test]
    fn excluding_a_device_leaves_it_out_but_keeps_its_items() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
        sandbox.add(&["--title", "From the laptop", "--priority", "P2"]);
        bind_second_device(&sandbox, "vm");
        assert_eq!(
            sandbox.json(&["device", "list"]).as_array().unwrap().len(),
            2
        );

        let error = sandbox.fail(&["fork", "--exclude", "laptop"]);
        assert!(error.contains("cannot leave out"), "{error}");
        let error = sandbox.fail(&["fork", "--exclude", "nonsense"]);
        assert!(error.contains("no device"), "{error}");

        let fork = sandbox.json(&["fork", "--exclude", "vm"]);
        assert_eq!(fork["excluded_devices"].as_array().unwrap().len(), 1);
        let devices = sandbox.json(&["device", "list"]);
        assert_eq!(devices.as_array().unwrap().len(), 1);
        assert_eq!(devices[0]["name"], "laptop");
        assert_eq!(sandbox.json(&["task", "list"]).as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_new_principal_gives_the_fork_its_own_key_and_leaves_the_parent_alone() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo", "--device-name", "laptop"]);
        sandbox.add(&["--title", "Written with the old key", "--priority", "P2"]);
        let parent = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let key_of = |id: &str| {
            std::fs::read_to_string(
                sandbox
                    .data
                    .join("workforce")
                    .join(id)
                    .join("principal.key"),
            )
            .unwrap()
        };
        let old_key = key_of(&parent);

        let fork = sandbox.json(&["fork", "--new-principal"]);
        assert_eq!(fork["announced"], false);
        let child = fork["workforce"].as_str().unwrap().to_string();
        assert_ne!(old_key, key_of(&child));
        assert_eq!(old_key, key_of(&parent), "the parent keeps its key");

        let item = sandbox.json(&["task", "list"]);
        let id = item[0]["id"].as_str().unwrap().to_string();
        let shown = sandbox.run(&["task", "show", short(&id)]);
        assert!(shown.contains("@ada"), "{shown}");
        let members = sandbox.json(&["members"]);
        assert_eq!(members[0]["handle"], "@ada");
        // The new key works for what needs a principal.
        sandbox.run(&["invite", "device"]);

        // And the other workforce on this machine still has its own.
        std::fs::write(
            sandbox.repository.join(".workforce.toml"),
            format!("id = \"{parent}\"\n"),
        )
        .unwrap();
        sandbox.run(&["invite", "device"]);
    }

    #[test]
    fn a_fork_without_a_new_principal_keeps_the_key_of_its_parent() {
        let sandbox = Sandbox::new();
        sandbox.run(&["init", "--name", "demo"]);
        let parent = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let child = sandbox.json(&["fork"])["workforce"]
            .as_str()
            .unwrap()
            .to_string();
        let key_of = |id: &str| {
            std::fs::read_to_string(
                sandbox
                    .data
                    .join("workforce")
                    .join(id)
                    .join("principal.key"),
            )
            .unwrap()
        };
        assert_eq!(key_of(&parent), key_of(&child));
    }
}

#[test]
fn steps_are_checked_and_unchecked_by_number() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&[
        "--title",
        "Build it",
        "--body",
        "## Plan\n\n- [ ] write parser\n- [ ] add tests\n- [ ] ship",
    ]);
    let steps = |wf: &Sandbox| -> Vec<bool> {
        wf.json(&["task", "show", short(&task)])["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|part| part["kind"] == "step")
            .map(|part| part["done"].as_bool().unwrap())
            .collect()
    };
    assert_eq!(steps(&wf), [false, false, false]);

    let output = wf.run(&["task", "check", short(&task), "1", "3"]);
    assert!(output.contains("checked [1] write parser, [3] ship (2/3 done)"));
    assert_eq!(steps(&wf), [true, false, true]);

    let output = wf.run(&["task", "check", short(&task), "1"]);
    assert!(output.contains("nothing changed: [1] write parser already checked"));

    let output = wf.run(&["task", "check", short(&task), "3", "--remove"]);
    assert!(output.contains("unchecked [3] ship (1/3 done)"));
    assert_eq!(steps(&wf), [true, false, false]);

    let shown = wf.run(&["task", "show", short(&task)]);
    assert!(shown.contains("- [x] write parser") && shown.contains("- [ ] add tests"));
    assert!(shown.contains("steps 1/3"), "{shown}");
    let listed = wf.run(&["task", "list"]);
    assert!(listed.contains("1/3"), "{listed}");
    let json = wf.json(&["task", "list"]);
    assert_eq!(json[0]["steps"]["done"], 1);
    assert_eq!(json[0]["steps"]["total"], 3);

    assert!(
        wf.fail(&["task", "check", short(&task), "4"])
            .contains("has 3 steps, there is no step 4")
    );
    assert!(
        wf.fail(&[
            "task",
            "edit",
            short(&task),
            "--body",
            "- [ ] same\n- [ ] same"
        ])
        .contains("appears twice")
    );
}

mod work {
    use super::*;
    use wf_cli::workspace::Workspace;
    use wf_core::event::{EventBody, SessionStarted};
    use wf_core::name::AgentName;
    use wf_core::session::SessionRole;
    use wf_daemon::DataDir;

    /// Starts a session of `coder` on the task the way the daemon will, and returns its id.
    fn start_session(wf: &Sandbox, task: &str) -> String {
        let mut workspace = Workspace::open(
            DataDir::new(wf.data.join("workforce")),
            &wf.repository,
            false,
        )
        .unwrap();
        let item = workspace.resolve_task(task).unwrap();
        let started = workspace
            .author(EventBody::SessionStarted(SessionStarted {
                agent: AgentName::new("coder").unwrap(),
                task: item,
                role: SessionRole::Work,
            }))
            .unwrap();
        wf_core::id::SessionId::from(started.id()).to_string()
    }

    fn as_session(wf: &Sandbox, session: &str, args: &[&str]) -> std::process::Output {
        wf.command(args)
            .env("WF_SESSION", session)
            .output()
            .unwrap()
    }

    #[test]
    fn an_agent_session_adds_and_removes_no_owner() {
        let wf = Sandbox::new();
        wf.run(&["init", "--name", "demo"]);
        wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
        let task = wf.add(&["--title", "Build it"]);
        let session = start_session(&wf, short(&task));
        for change in ["add", "remove"] {
            let output = as_session(&wf, &session, &["owner", change, "@bob"]);
            assert!(!output.status.success());
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(error.contains("cannot add or remove owners"), "{error}");
        }
    }

    #[test]
    fn an_agent_session_cannot_rename_the_workforce() {
        let wf = Sandbox::new();
        wf.run(&["init", "--name", "demo"]);
        wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
        let task = wf.add(&["--title", "Build it"]);
        let session = start_session(&wf, short(&task));

        let output = as_session(&wf, &session, &["rename", "mine"]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("an agent session cannot rename the workforce"),
            "{error}"
        );
        assert_eq!(wf.json(&["status"])["name"], "demo");
    }

    #[test]
    fn an_agent_comments_on_its_item_and_on_its_steps() {
        let wf = Sandbox::new();
        wf.run(&["init", "--name", "demo"]);
        wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
        let task = wf.add(&[
            "--title",
            "Build it",
            "--body",
            "- [ ] pick storage\n- [ ] write it",
        ]);
        let session = start_session(&wf, short(&task));

        let output = as_session(&wf, &session, &["comment", short(&task), "halfway there"]);
        assert!(output.status.success());
        let output = as_session(
            &wf,
            &session,
            &[
                "comment",
                short(&task),
                "chose redb over sqlite",
                "--step",
                "1",
                "--done",
            ],
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let shown = wf.json(&["task", "show", short(&task)]);
        let steps: Vec<bool> = shown["body"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|part| part["kind"] == "step")
            .map(|part| part["done"].as_bool().unwrap())
            .collect();
        assert_eq!(steps, [true, false]);
        let comments = comments(&shown);
        let reports: Vec<&Value> = comments
            .as_array()
            .unwrap()
            .iter()
            .filter(|note| note["session"].is_string())
            .collect();
        assert_eq!(reports.len(), 2);
        let on_step = reports
            .iter()
            .find(|note| note["step"].is_object())
            .expect("a report on a step");
        assert_eq!(on_step["text"], "chose redb over sqlite");
        assert_eq!(on_step["step"]["number"], 1);
        assert!(
            on_step["session"]
                .as_str()
                .unwrap()
                .starts_with("coder work")
        );

        let text = wf.run(&["task", "show", short(&task)]);
        assert!(text.contains("on step 1"), "{text}");

        wf.run(&[
            "task",
            "edit",
            short(&task),
            "--body",
            "- [ ] pick a database",
        ]);
        let text = wf.run(&["task", "show", short(&task)]);
        assert!(text.contains("chose redb over sqlite"), "{text}");
        assert!(text.contains("a step since edited"), "{text}");
    }

    #[test]
    fn a_comment_names_a_step_that_exists() {
        let wf = Sandbox::new();
        wf.run(&["init", "--name", "demo"]);
        wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
        let task = wf.add(&["--title", "Build it", "--body", "- [ ] only step"]);
        let session = start_session(&wf, short(&task));
        let output = as_session(
            &wf,
            &session,
            &["comment", short(&task), "x", "--step", "2"],
        );
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("has 1 steps, there is no step 2")
        );
        let output = as_session(&wf, &session, &["comment", short(&task), "x", "--done"]);
        assert!(!output.status.success(), "--done needs --step");
    }
}

#[test]
fn items_name_a_review_level_from_the_policy() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "Careful", "--review", "standard"]);
    let review = |wf: &Sandbox| wf.json(&["task", "show", short(&task)])["review"].clone();
    assert_eq!(review(&wf), "standard");
    assert!(
        wf.run(&["task", "show", short(&task)])
            .contains("review=standard")
    );

    wf.run(&["task", "edit", short(&task), "--review", "critical"]);
    assert_eq!(review(&wf), "critical");
    wf.run(&["task", "edit", short(&task), "--review", "default"]);
    assert_eq!(review(&wf), "manual", "the policy's for tasks applies");
    wf.run(&["task", "edit", short(&task), "--review", "none"]);
    assert_eq!(review(&wf), "none");

    let message = wf.fail(&["task", "add", "--title", "x", "--review", "ghost"]);
    assert!(message.contains("no review level `ghost`"), "{message}");
    let message = wf.fail(&["task", "edit", short(&task), "--review", "ghost"]);
    assert!(message.contains("no review level `ghost`"), "{message}");
}

#[test]
fn items_name_a_recovery_level_from_the_policy() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let task = wf.add(&["--title", "Fragile", "--recovery", "none"]);
    let recovery = |wf: &Sandbox| wf.json(&["task", "show", short(&task)])["recovery"].clone();
    assert_eq!(recovery(&wf), "none");
    assert!(
        wf.run(&["task", "show", short(&task)])
            .contains("recovery=none")
    );
    wf.run(&["task", "edit", short(&task), "--recovery", "default"]);
    assert_eq!(recovery(&wf), "standard", "the policy's for tasks applies");

    let message = wf.fail(&["task", "add", "--title", "x", "--recovery", "ghost"]);
    assert!(message.contains("no recovery level `ghost`"), "{message}");
    let message = wf.fail(&["task", "edit", short(&task), "--recovery", "ghost"]);
    assert!(message.contains("no recovery level `ghost`"), "{message}");
}

#[test]
fn permissions_test_runs_the_deciders_of_the_machine_config() {
    let wf = Sandbox::new();
    let allowed = wf.json(&["permissions", "test", "--command", "wf task list | head"]);
    assert_eq!(allowed["permission"], "allow");
    assert_eq!(allowed["by"]["kind"], "rules");

    let config = wf.root.path().join("config/workforce");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("config.toml"),
        r#"
[[permissions.decider]]
kind = "rules"

[[permissions.decider]]
kind = "hook"
command = ["/bin/sh", "-c", "echo '{\"permission\": \"deny\", \"reason\": \"never rm\"}'"]
"#,
    )
    .unwrap();
    let denied = wf.run(&["permissions", "test", "--command", "rm -rf /"]);
    assert_eq!(
        denied,
        "passed by rules: no rule covers it\ndenied by hook /bin/sh: never rm\n"
    );

    std::fs::write(
        config.join("config.toml"),
        "[[permissions.decider]]\nkind = \"shell\"\n",
    )
    .unwrap();
    let broken = wf.fail(&["permissions", "test", "--command", "ls"]);
    assert!(broken.contains("config.toml"), "{broken}");
}

#[test]
fn an_agent_that_starts_automatically_is_hosted_here_and_status_flags_one_that_is_not() {
    let wf = Sandbox::new();
    wf.json(&["init", "--name", "demo"]);
    let added = wf.run(&[
        "agent",
        "add",
        "worker",
        "--harness",
        "claude-code",
        "--start",
        "auto",
    ]);
    assert!(added.contains("this device runs it"), "{added}");
    let devices = wf.json(&["device", "list"]);
    assert_eq!(devices[0]["agents"]["worker"], 1, "{devices}");
    let status = wf.json(&["status"]);
    assert!(status["flagged"].as_array().unwrap().is_empty(), "{status}");

    let manual = wf.run(&["agent", "add", "helper", "--harness", "claude-code"]);
    assert!(!manual.contains("runs it"), "{manual}");

    // Hosting something else replaces the list, which leaves the worker with no device.
    wf.run(&["device", "edit", "--agent", "helper=1"]);
    let flagged = wf.json(&["status"])["flagged"].to_string();
    assert!(flagged.contains("no device hosts it"), "{flagged}");
}

#[test]
fn an_edit_has_this_device_run_an_agent_only_when_it_makes_it_start_automatically() {
    let wf = Sandbox::new();
    wf.json(&["init", "--name", "demo"]);
    let add = ["agent", "add", "worker", "--harness", "claude-code"];
    wf.run(&[&add[..], &["--start", "auto"]].concat());
    wf.run(&["agent", "add", "helper", "--harness", "claude-code"]);
    wf.run(&["device", "edit", "--agent", "helper=1"]);
    let hosted = || wf.json(&["device", "list"])[0]["agents"].clone();
    let only_helper = serde_json::json!({ "helper": 1 });

    // Taken off this device, it stays off whatever else is edited.
    let edited = wf.run(&["agent", "edit", "worker", "--model", "deep"]);
    assert!(!edited.contains("runs it"), "{edited}");
    assert_eq!(hosted(), only_helper);
    wf.run(&["agent", "edit", "worker", "--start", "manual"]);
    assert_eq!(hosted(), only_helper);

    let started = wf.run(&["agent", "edit", "worker", "--start", "auto"]);
    assert!(started.contains("this device runs it"), "{started}");
    assert_eq!(hosted(), serde_json::json!({ "helper": 1, "worker": 1 }));
}

#[test]
fn archive_by_state_takes_every_finished_item() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let open = wf.add(&["--title", "still open"]);
    let done_task = wf.add(&["--title", "done task"]);
    let fixed_bug = wf.add(&["--title", "fixed bug"]);
    wf.run(&["task", "done", short(&done_task), short(&fixed_bug)]);
    let dropped_task = wf.add(&["--title", "dropped task"]);
    wf.run(&["task", "cancel", short(&dropped_task)]);
    let wontfix_bug = wf.add(&["--title", "wontfix bug"]);
    wf.run(&["task", "cancel", short(&wontfix_bug)]);

    assert!(
        wf.fail(&["task", "archive", short(&open), "--done"])
            .contains("cannot be used with")
    );

    let archived = wf.json(&["task", "archive", "--done"]);
    let mut items: Vec<&str> = archived["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|id| id.as_str().unwrap())
        .collect();
    items.sort();
    let mut expected = vec![done_task.as_str(), fixed_bug.as_str()];
    expected.sort();
    assert_eq!(items, expected);
    assert_eq!(archived["events"].as_array().unwrap().len(), 2);

    let message = wf.run(&["task", "archive", "--cancelled"]);
    assert!(message.starts_with("archived 2 tasks: #"), "{message}");
    assert!(message.contains(short(&dropped_task)), "{message}");
    assert!(message.contains(short(&wontfix_bug)), "{message}");

    assert_eq!(titles(&wf.json(&["task", "list"])), ["still open"]);
    let nothing = wf.run(&["task", "archive", "--done", "--cancelled"]);
    assert!(
        nothing.contains("nothing to archive: no live task is done or cancelled"),
        "{nothing}"
    );
}

#[test]
fn the_checkout_and_wfs_repository_follow_each_other_where_one_fast_forwards_the_other() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let stderr = |args: &[&str]| {
        let output = common::output(&mut wf.command(args));
        assert!(output.status.success(), "wf {args:?} failed");
        String::from_utf8(output.stderr).unwrap()
    };
    let commit = |name: &str, text: &str| {
        std::fs::write(wf.repository.join(name), text).unwrap();
        git_in(&wf.repository, &["add", name]);
        git_in(&wf.repository, &["commit", "--quiet", "-m", name]);
    };
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    let tip = |directory: &std::path::Path| git_in(directory, &["rev-parse", "main"]);
    assert_eq!(stderr(&["task", "list"]), "");
    assert!(wf.json(&["status"])["checkout_targets"] == serde_json::json!([]));

    // Ahead: commands that start no agent warn, those that lead to one push.
    commit("own.txt", "own\n");
    let warned = stderr(&["task", "list"]);
    assert!(
        warned.starts_with("warning: main here has 1 commit that wf's repository lacks"),
        "{warned}"
    );
    assert!(warned.ends_with("`git push wf main`\n"), "{warned}");
    assert_eq!(warned.lines().count(), 1, "{warned}");
    assert_eq!(stderr(&["task", "list", "--json"]), "", "not with --json");
    let status = wf.run(&["status"]);
    let lines: Vec<&str> = status.lines().collect();
    assert!(
        lines[1].starts_with("target: main here has 1 commit"),
        "{status}"
    );
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("next: main here has 1 commit")),
        "{status}"
    );
    assert!(
        !stderr(&["status"]).contains("warning"),
        "said once, in the status"
    );
    commit("more.txt", "more\n");
    assert_eq!(
        stderr(&["task", "add", "--title", "Started"]),
        "main: pushed 2 commits to wf\n"
    );
    assert_eq!(tip(&bare), tip(&wf.repository));
    assert_eq!(stderr(&["task", "list"]), "");
    assert!(!wf.run(&["status"]).contains("target:"));

    // Behind, as after merges: every command fast-forwards the checkout, files and all.
    commit("file.txt", "merged\n");
    git_in(&wf.repository, &["push", "--quiet", "wf", "main"]);
    git_in(&wf.repository, &["reset", "--quiet", "--hard", "HEAD~1"]);
    assert_eq!(
        stderr(&["task", "list"]),
        "main: fast-forwarded 1 merged commit from wf\n"
    );
    assert_eq!(tip(&wf.repository), tip(&bare));
    let file = wf.repository.join("file.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "merged\n");

    // Not over uncommitted changes it would touch: the status says what to run.
    git_in(&wf.repository, &["reset", "--quiet", "--hard", "HEAD~1"]);
    std::fs::write(&file, "mine\n").unwrap();
    assert_eq!(stderr(&["task", "list"]), "");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine\n");
    let status = wf.run(&["status"]);
    assert!(
        status.contains(
            "target: main here is 1 commit behind wf's repository: `git switch main && git pull`"
        ),
        "{status}"
    );
    git_in(&wf.repository, &["checkout", "--quiet", "--", "file.txt"]);
    assert_eq!(
        stderr(&["status"]),
        "main: fast-forwarded 1 merged commit from wf\n"
    );
    assert_eq!(tip(&wf.repository), tip(&bare));

    // With another branch checked out, the target moves alone.
    git_in(&wf.repository, &["switch", "--quiet", "-c", "own"]);
    git_in(
        &wf.repository,
        &["branch", "--quiet", "--force", "main", "HEAD~1"],
    );
    assert_eq!(
        stderr(&["task", "list"]),
        "main: fast-forwarded 1 merged commit from wf\n"
    );
    assert_eq!(tip(&wf.repository), tip(&bare));
    assert_eq!(
        git_in(&wf.repository, &["symbolic-ref", "--short", "HEAD"]),
        "own"
    );

    // Each side with a commit the other lacks diverges: nothing moves, and every command warns.
    git_in(&wf.repository, &["switch", "--quiet", "main"]);
    git_in(&wf.repository, &["reset", "--quiet", "--hard", "HEAD~1"]);
    commit("other.txt", "other\n");
    let (checkout_tip, bare_tip) = (tip(&wf.repository), tip(&bare));
    for args in [
        &["task", "list"][..],
        &["task", "add", "--title", "Diverged"],
    ] {
        let warned = stderr(args);
        assert!(warned.contains("have diverged"), "{warned}");
        assert!(
            warned.contains("`git switch main && git fetch wf main && git rebase FETCH_HEAD`"),
            "{warned}"
        );
    }
    assert_eq!((tip(&wf.repository), tip(&bare)), (checkout_tip, bare_tip));

    // The command it names rebases main, not the branch that happens to be checked out.
    git_in(&wf.repository, &["switch", "--quiet", "own"]);
    commit("unrelated.txt", "unrelated\n");
    let own_tip = git_in(&wf.repository, &["rev-parse", "own"]);
    let warned = stderr(&["task", "list"]);
    run_named_command(&wf.repository, &warned);
    assert_eq!(git_in(&wf.repository, &["rev-parse", "own"]), own_tip);
    assert_eq!(
        git_in(&wf.repository, &["rev-parse", "main~1"]),
        tip(&bare),
        "main is rebased onto wf's"
    );
}

/// Runs the first command in backticks in `text`, git commands joined by `&&`, in `checkout`.
fn run_named_command(checkout: &std::path::Path, text: &str) {
    let command = text.split('`').nth(1).expect("a command in backticks");
    for step in command.split(" && ") {
        let arguments = step.strip_prefix("git ").expect("a git command");
        let arguments: Vec<&str> = arguments.split(' ').collect();
        wf_vcs::testing::git_in(checkout, &arguments);
    }
}

/// A checkout of a machine that did not make the rewrite, with a commit of its own on top of what
/// the rewrite replaced. The policy's target has a remote-tracking branch, another has none.
#[test]
fn the_command_named_after_an_adopted_rewrite_keeps_only_the_checkouts_own_commit() {
    use wf_core::session::CommitId;
    use wf_core::testing::{into_target, target_moved};
    use wf_vcs::testing::{git_in, init_repository};

    /// What the checkout had when the rewrite came.
    #[derive(Debug, PartialEq)]
    enum Own {
        Unpushed,
        /// Pushed at the same time as the rewrite, which won.
        LostPush,
    }

    for (target, own) in [
        ("main", Own::Unpushed),
        ("release", Own::Unpushed),
        ("main", Own::LostPush),
        ("release", Own::LostPush),
    ] {
        let case = format!("{target}, {own:?}");
        let wf = Sandbox::new();
        init_repository(&wf.repository);
        wf.run(&["init", "--name", "demo"]);
        let git = |args: &[&str]| git_in(&wf.repository, args);
        if target != "main" {
            git(&["switch", "--quiet", "-c", target]);
            wf.add(&["--title", "Fix", "--target", target]);
        }
        let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
        let bare = wf_vcs::bare_repository(
            &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
        );
        let commit = |name: &str| {
            std::fs::write(wf.repository.join(name), name).unwrap();
            git(&["add", name]);
            git(&["commit", "--quiet", "-m", name]);
            git(&["rev-parse", "HEAD"])
        };
        let moved = |to: &str, onto: &str| {
            let id = |id: &str| CommitId::Git(id.parse().unwrap());
            wf.author(into_target(target_moved(id(to), id(onto)), target));
        };
        let start = git(&["rev-parse", "HEAD"]);
        let secret = commit("secret.txt");
        git(&["push", "--quiet", "wf", target]);
        moved(&secret, &start);
        let pushed = commit("own.txt");

        let tree = format!("{start}^{{tree}}");
        let rewritten = git_in(
            &bare,
            &["commit-tree", &tree, "-p", &start, "-m", "rewritten"],
        );
        moved(&rewritten, &secret);
        if own == Own::LostPush {
            git(&["push", "--quiet", "wf", target]);
            moved(&pushed, &secret);
        }
        let reference = format!("refs/heads/{target}");
        git_in(&bare, &["update-ref", &reference, &rewritten]);

        let status = wf.json(&["status"])["checkout_targets"][0].clone();
        let status = status.as_str().expect("it diverged").to_string();
        assert!(status.contains("was rewritten"), "{case}: {status}");
        let mut named = vec![status];
        if own == Own::LostPush {
            let inbox = wf.json(&["inbox"]);
            assert_eq!(inbox[0]["kind"], "lost_push", "{case}: {inbox}");
            named.push(inbox[0]["what"].as_str().unwrap().to_string());
        }
        for text in named {
            git(&["reset", "--quiet", "--hard", &pushed]);
            run_named_command(&wf.repository, &text);
            assert_eq!(
                git(&["log", "--format=%s", &format!("{start}..{target}")]),
                "own.txt\nrewritten",
                "{case}, after: {text}"
            );
            assert!(!wf.repository.join("secret.txt").exists(), "{case}");
        }
        git(&["push", "--quiet", "wf", target]);
    }
}

/// The push left its commit in the reflog of `wf/main`, where `git pull --rebase` would find it and
/// leave it out.
#[test]
fn the_commands_named_after_a_lost_push_put_its_commit_on_top_of_the_winner() {
    use wf_core::session::CommitId;
    use wf_core::testing::target_moved;
    use wf_vcs::testing::{git_in, init_repository};

    let from_inbox = |wf: &Sandbox| {
        let inbox = wf.json(&["inbox"]);
        let lost = inbox.as_array().unwrap().iter();
        let lost: Vec<_> = lost.filter(|entry| entry["kind"] == "lost_push").collect();
        assert_eq!(lost.len(), 1, "{inbox}");
        lost[0]["what"].as_str().unwrap().to_string()
    };
    let from_status = |wf: &Sandbox| {
        let targets = wf.json(&["status"])["checkout_targets"].clone();
        targets[0].as_str().expect("main diverged").to_string()
    };
    let named_by: [&dyn Fn(&Sandbox) -> String; 2] = [&from_inbox, &from_status];
    for named in named_by {
        let wf = Sandbox::new();
        init_repository(&wf.repository);
        wf.run(&["init", "--name", "demo"]);
        let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
        let bare = wf_vcs::bare_repository(
            &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
        );
        let git = |args: &[&str]| git_in(&wf.repository, args);
        let start = git(&["rev-parse", "main"]);

        std::fs::write(wf.repository.join("own.txt"), "own\n").unwrap();
        git(&["add", "own.txt"]);
        git(&["commit", "--quiet", "-m", "own"]);
        git(&["push", "--quiet", "wf", "main"]);
        let pushed = git(&["rev-parse", "main"]);

        // Another move from the same commit came earlier, so wf's repository goes back to it.
        let tree = format!("{start}^{{tree}}");
        let winner = git_in(&bare, &["commit-tree", &tree, "-p", &start, "-m", "winner"]);
        let commit = |id: &str| CommitId::Git(id.parse().unwrap());
        wf.author(target_moved(commit(&winner), commit(&start)));
        wf.author(target_moved(commit(&pushed), commit(&start)));
        git_in(&bare, &["update-ref", "refs/heads/main", &winner]);

        let text = named(&wf);
        run_named_command(&wf.repository, &text);
        assert_eq!(
            git(&["log", "--format=%s", &format!("{winner}..main")]),
            "own",
            "after: {text}"
        );
        assert_eq!(git(&["rev-parse", "main~1"]), winner, "after: {text}");
        assert!(wf.repository.join("own.txt").is_file(), "after: {text}");
        git(&["push", "--quiet", "wf", "main"]);
    }
}

/// A branch the principal makes in the checkout becomes a target by naming it.
#[test]
fn a_target_that_a_task_names_is_taken_from_the_checkout_and_followed_both_ways() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let git = |args: &[&str]| git_in(&wf.repository, args);
    let stderr = |args: &[&str]| {
        let output = common::output(&mut wf.command(args));
        assert!(output.status.success(), "wf {args:?} failed");
        String::from_utf8(output.stderr).unwrap()
    };
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    let branches = || git_in(&bare, &["branch", "--format=%(refname:short)"]);
    let tip = |directory: &std::path::Path| git_in(directory, &["rev-parse", "release"]);
    let commit_on_release = |name: &str| {
        git(&["switch", "--quiet", "release"]);
        git(&["commit", "--quiet", "--allow-empty", "-m", name]);
        git(&["switch", "--quiet", "main"]);
    };

    // One that is nowhere is refused, and no task is there.
    let refused = wf.fail(&["task", "add", "--title", "Fix", "--target", "release"]);
    assert!(refused.contains("there is no branch release"), "{refused}");
    assert!(refused.contains("git branch release <commit>"), "{refused}");
    wf.fail(&["bundle", "add", "--title", "Fixes", "--target", "release"]);
    assert_eq!(wf.json(&["task", "list"]).as_array().unwrap().len(), 0);
    assert_eq!(wf.json(&["bundle", "list"]).as_array().unwrap().len(), 0);

    git(&["branch", "release"]);
    git(&["branch", "private"]);
    git(&["config", "branch.release.remote", "origin"]);
    git(&["config", "branch.release.merge", "refs/heads/release"]);
    let config = || git(&["config", "--local", "--list"]);
    let configured = config();
    assert_eq!(stderr(&["task", "list"]), "", "it is no target yet");
    assert_eq!(
        stderr(&["task", "add", "--title", "Fix", "--target", "release"]),
        "release: pushed to wf, as a new branch\n"
    );
    assert_eq!(branches(), "main\nrelease");

    let listed = wf.json(&["task", "list"]);
    let fix = listed[0]["id"].as_str().unwrap().to_string();
    assert_eq!(listed[0]["target"], "release");
    assert!(wf.run(&["task", "list"]).contains("Fix → release"));
    let shown = wf.run(&["task", "show", short(&fix)]);
    assert!(shown.contains("target=release"), "{shown}");
    let status = wf.run(&["status"]);
    assert!(
        status.contains("other targets: release (1 task)\n"),
        "{status}"
    );
    let plain = wf.add(&["--title", "Plain", "--target", "main"]);
    let shown = wf.run(&["task", "show", short(&plain)]);
    assert!(!shown.contains("target="), "the policy's: {shown}");

    // Ahead: a command that starts no agent warns, one that leads to one pushes.
    commit_on_release("first");
    let warned = stderr(&["task", "list"]);
    assert!(
        warned.starts_with("warning: release here has 1 commit"),
        "{warned}"
    );
    assert!(warned.ends_with("`git push wf release`\n"), "{warned}");
    assert_eq!(
        stderr(&["task", "open", short(&fix)]),
        "release: pushed 1 commit to wf\n"
    );
    assert_eq!(tip(&bare), tip(&wf.repository));

    // Behind, though another branch is checked out.
    git(&["branch", "--quiet", "--force", "release", "release~1"]);
    assert_eq!(
        stderr(&["task", "list"]),
        "release: fast-forwarded 1 merged commit from wf\n"
    );
    assert_eq!(tip(&bare), tip(&wf.repository));

    // Diverged: the command does not rebase what is checked out onto it.
    git(&["branch", "--quiet", "--force", "release", "release~1"]);
    commit_on_release("other");
    let warned = stderr(&["task", "list"]);
    assert!(
        warned.contains("`git switch release && git fetch wf release && git rebase FETCH_HEAD`"),
        "{warned}"
    );
    git(&["branch", "--quiet", "--force", "release", "wf/release"]);

    // Once nothing goes into it, it is the principal's own again.
    wf.run(&["task", "edit", short(&fix), "--no-target"]);
    assert!(wf.json(&["task", "show", short(&fix)])["target"].is_null());
    commit_on_release("private again");
    assert_eq!(stderr(&["task", "add", "--title", "Other"]), "");
    assert_ne!(tip(&bare), tip(&wf.repository));

    // A bundle gives it to its tasks, and the branch is brought up to date.
    assert_eq!(
        stderr(&["bundle", "add", "--title", "Fixes", "--target", "release"]),
        "release: pushed 1 commit to wf\n"
    );
    let bundle = wf.json(&["bundle", "list"])[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    wf.run(&["task", "edit", short(&fix), "--bundle", short(&bundle)]);
    assert_eq!(wf.json(&["task", "show", short(&fix)])["target"], "release");
    let shown = wf.run(&["bundle", "show", short(&bundle)]);
    assert!(shown.contains("target=release"), "{shown}");
    wf.run(&["bundle", "edit", short(&bundle), "--no-target"]);
    assert!(wf.json(&["task", "show", short(&fix)])["target"].is_null());

    // A branch that went away since keeps its task from being opened.
    let gone = wf.add(&["--title", "Gone", "--target", "release", "--draft"]);
    // Not `branch --delete`, which takes the upstream along.
    git(&["update-ref", "-d", "refs/heads/release"]);
    git_in(
        &bare,
        &["branch", "--quiet", "--delete", "--force", "release"],
    );
    let refused = wf.fail(&["task", "open", short(&gone)]);
    assert!(refused.contains("there is no branch release"), "{refused}");
    assert_eq!(
        wf.json(&["task", "show", short(&gone)])["state"],
        "draft",
        "nothing moved"
    );
    git(&["branch", "--quiet", "release"]);
    assert_eq!(
        stderr(&["task", "open", short(&gone)]),
        "release: pushed to wf, as a new branch\n"
    );

    // Nothing of this touched the upstream, or sent another branch along.
    assert_eq!(config(), configured);
    git(&["switch", "--quiet", "private"]);
    git(&["commit", "--quiet", "--allow-empty", "-m", "private"]);
    git(&["push", "--quiet", "wf"]);
    assert_eq!(branches(), "main\nrelease");
}

/// Work goes into the checkout's branch also with the merge that finishes its last task.
#[test]
fn the_last_merge_into_a_target_still_reaches_the_checkout() {
    use wf_core::session::CommitId;
    use wf_core::testing::{into_target, target_moved};
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    git_in(&wf.repository, &["branch", "release"]);
    let fix = wf.add(&["--title", "Fix", "--target", "release"]);
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    let start = git_in(&bare, &["rev-parse", "release"]);
    let start = CommitId::Git(start.parse().unwrap());
    wf.author(into_target(target_moved(start, start), "release"));
    wf.run(&["task", "done", short(&fix)]);
    let merged = git_in(
        &wf.repository,
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "merged"],
    );
    let refspec = format!("{merged}:refs/heads/release");
    git_in(&wf.repository, &["push", "--quiet", "wf", &refspec]);
    wf.run(&["task", "list"]);
    assert_eq!(git_in(&wf.repository, &["rev-parse", "release"]), merged);
}

/// In merge mode `origin` wf's repository follows the origin: the checkout's commits go to the
/// origin, so nothing pushes them to `wf`, and the hints say `origin`.
#[test]
fn in_merge_mode_origin_the_checkout_is_not_pushed_to_wf_and_the_hints_say_origin() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let origin = wf.root.path().join("origin.git");
    git_in(
        wf.root.path(),
        &[
            "clone",
            "--quiet",
            "--bare",
            wf.repository.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    let policy = wf.run(&["policy", "show"]);
    let changed = policy.replace(
        "mode = \"local\"\n",
        &format!("mode = \"origin\"\nrepository = \"{}\"\n", origin.display()),
    );
    assert_ne!(changed, policy);
    let path = wf.root.path().join("origin-mode.toml");
    std::fs::write(&path, changed).unwrap();
    wf.run(&["policy", "apply", path.to_str().unwrap()]);
    let stderr = |args: &[&str]| {
        let output = common::output(&mut wf.command(args));
        assert!(output.status.success(), "wf {args:?} failed");
        String::from_utf8(output.stderr).unwrap()
    };
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    let tip = |directory: &std::path::Path| git_in(directory, &["rev-parse", "main"]);
    let before = tip(&bare);

    std::fs::write(wf.repository.join("own.txt"), "own\n").unwrap();
    git_in(&wf.repository, &["add", "own.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "own"]);
    let warned = stderr(&["task", "add", "--title", "Started"]);
    assert!(
        warned.starts_with("warning: main here has 1 commit that wf's repository lacks"),
        "{warned}"
    );
    assert!(warned.ends_with("`git push origin main`\n"), "{warned}");
    assert_eq!(tip(&bare), before, "nothing pushed to wf");

    // Diverged: rebased onto the origin's.
    git_in(&bare, &["update-ref", "refs/heads/main", "main", &before]);
    let merged = git_in(
        &bare,
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "merged"],
    );
    git_in(&bare, &["update-ref", "refs/heads/main", &merged]);
    let warned = stderr(&["task", "list"]);
    assert!(
        warned.contains("`git switch main && git fetch origin main && git rebase FETCH_HEAD`"),
        "{warned}"
    );

    // A task's own target has to be at the origin, where the principal pushes it.
    let into_release = ["task", "add", "--title", "Fix", "--target", "release"];
    let refused = wf.fail(&into_release);
    assert!(
        refused.contains("git branch release <commit> && git push origin release"),
        "{refused}"
    );
    git_in(&wf.repository, &["branch", "release"]);
    let refused = wf.fail(&into_release);
    assert!(
        refused.contains("no branch release at the origin"),
        "{refused}"
    );
    assert!(refused.contains("git push origin release"), "{refused}");
    let origin = origin.to_str().unwrap();
    git_in(&wf.repository, &["push", "--quiet", origin, "release"]);
    wf.run(&into_release);
    let branches = git_in(&bare, &["branch", "--format=%(refname:short)"]);
    assert_eq!(branches, "main", "the daemon brings it from the origin");
}

#[test]
fn adopting_a_target_without_a_daemon_says_the_daemon_is_needed() {
    let wf = Sandbox::new();
    wf_vcs::testing::init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);

    let error = wf.fail(&["target", "adopt", "275857e0"]);
    assert!(error.contains("wf daemon start"), "{error}");
    assert!(!error.contains("nothing to adopt"), "{error}");
}

#[test]
fn a_rewritten_target_is_adopted_by_its_name_or_waits_in_the_inbox_until_the_principal_adopts_it() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let daemon = wf.start_daemon();
    let wait_for = |what: &str, done: &dyn Fn() -> bool| {
        for _ in 0..600 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("{what}");
    };
    let moves = || {
        wf.json(&["log"])
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event.to_string().contains("TargetMoved"))
            .count()
    };
    std::fs::write(wf.repository.join("own.txt"), "own\n").unwrap();
    git_in(&wf.repository, &["add", "own.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "own"]);
    // Pushed by `wf`, which tells the daemon.
    wf.run(&["task", "add", "--title", "Pushes"]);
    wait_for("the push is written", &|| moves() == 1);

    // The last commit rewritten with a new message, the history below it kept, and adopted by the
    // name of the branch it is pushed to.
    git_in(&wf.repository, &["checkout", "--quiet", "-b", "rewrite"]);
    git_in(
        &wf.repository,
        &["commit", "--amend", "--quiet", "-m", "own, rewritten"],
    );
    let adopted = git_in(&wf.repository, &["rev-parse", "rewrite"]);
    let error = wf.fail(&["target", "adopt", "rewrite"]);
    assert!(error.contains("git push wf"), "{error}");
    git_in(&wf.repository, &["push", "--quiet", "wf", "rewrite"]);
    let said = wf.run(&["target", "adopt", "rewrite"]);
    assert!(said.contains(&adopted[..8]), "{said}");
    assert_eq!(moves(), 2);
    let inbox = || wf.json(&["inbox"]);
    assert_eq!(inbox().as_array().unwrap().len(), 0, "{}", inbox());
    git_in(&wf.repository, &["fetch", "--quiet", "wf"]);
    assert_eq!(git_in(&wf.repository, &["rev-parse", "wf/main"]), adopted);
    git_in(&wf.repository, &["checkout", "--quiet", "main"]);
    git_in(&wf.repository, &["reset", "--quiet", "--hard", "rewrite"]);

    // Rewritten while no daemon runs: the next one finds it as it starts, where a running one
    // would find it when it next looks for pushes.
    daemon.stop();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    let rewritten = git_in(&bare, &["commit-tree", "main^{tree}", "-m", "rewritten"]);
    git_in(&bare, &["update-ref", "refs/heads/main", &rewritten]);
    let daemon = wf.start_daemon();
    let short = &rewritten[..8];
    let unrelated = |inbox: &serde_json::Value| {
        inbox
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["kind"] == "unrelated_target")
    };
    wait_for("the inbox says so", &|| unrelated(&inbox()));
    let entry = inbox()[0]["what"].as_str().unwrap().to_string();
    assert!(
        entry.contains(&format!("`wf target adopt {short}`")),
        "{entry}"
    );
    assert!(entry.contains(&adopted[..8]), "{entry}");
    let status = wf.run(&["status"]);
    assert!(status.contains("waiting on you: 1"), "{status}");
    assert!(status.contains("! no merge into main starts"), "{status}");

    let error = wf.fail(&["target", "adopt", &adopted]);
    assert!(
        error.contains(&format!("the target is at {short}")),
        "{error}"
    );
    assert_eq!(moves(), 2, "nothing is taken for a push");

    wf.run(&["target", "adopt", short]);
    assert!(!unrelated(&inbox()));
    assert_eq!(moves(), 3);
    let error = wf.fail(&["target", "adopt", short]);
    assert!(error.contains("nothing to adopt"), "{error}");
    daemon.stop();
}

#[test]
fn a_fork_starts_with_the_repository_of_its_parent_and_the_checkout_pushes_to_it() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let fork = wf.json(&["fork"]);
    let child: wf_core::id::WorkforceId = fork["workforce"].as_str().unwrap().parse().unwrap();
    assert!(wf.json(&["status"])["checkout_targets"] == serde_json::json!([]));

    std::fs::write(wf.repository.join("own.txt"), "own\n").unwrap();
    git_in(&wf.repository, &["add", "own.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "own"]);
    assert!(wf.json(&["status"])["checkout_targets"] != serde_json::json!([]));
    git_in(&wf.repository, &["push", "--quiet", "wf", "main"]);
    assert!(wf.json(&["status"])["checkout_targets"] == serde_json::json!([]));
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&child),
    );
    assert_eq!(
        git_in(&bare, &["rev-parse", "main"]),
        git_in(&wf.repository, &["rev-parse", "main"])
    );
}

/// A merge moves the target before the log records it as merged; the work is there all the while.
#[test]
fn the_diff_of_work_whose_merge_is_not_in_the_log_yet_is_what_the_merge_brought_in() {
    use wf_core::id::{SessionId, TaskId};
    use wf_core::item::TaskState;
    use wf_core::session::CommitId;
    use wf_core::testing::{moved, start_session, submit_session};
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let item = wf.add(&["--title", "Say hello"]);
    let id: TaskId = item.parse().unwrap();
    let git = |args: &[&str]| git_in(&wf.repository, args);

    let branch = wf_vcs::task_branch(id);
    git(&["checkout", "--quiet", "-b", &branch]);
    std::fs::write(wf.repository.join("hello.txt"), "hello\n").unwrap();
    git(&["add", "hello.txt"]);
    git(&["commit", "--quiet", "-m", "say hello"]);
    let commit = git(&["rev-parse", "HEAD"]);
    git(&["push", "--quiet", "wf", &branch]);
    git(&["checkout", "--quiet", "main"]);
    let session = SessionId::from(wf.author(start_session("coder", id)).id());
    wf.author(moved(id, TaskState::Review));
    wf.author(submit_session(
        session,
        CommitId::Git(commit.parse().unwrap()),
    ));
    let before = wf.json(&["task", "diff", short(&item)]);
    assert!(before["merge"].is_null(), "{before}");

    git(&["merge", "--quiet", "--no-ff", "-m", "Merge", &branch]);
    let merge = git(&["rev-parse", "main"]);
    git(&["push", "--quiet", "wf", "main"]);
    let diff = wf.json(&["task", "diff", short(&item)]);
    assert_eq!(diff["merge"], merge.as_str(), "{diff}");
    assert_eq!(diff["commit"], commit.as_str(), "{diff}");
    assert_eq!(diff["committed"], before["committed"], "{diff}");
    let text = wf.run(&["task", "diff", short(&item)]);
    assert!(text.contains("+hello"), "{text}");
}

#[test]
fn init_in_a_git_repository_makes_the_bare_repository_the_remote_of_the_checkout() {
    use wf_vcs::testing::{git_in, init_repository};

    let wf = Sandbox::new();
    init_repository(&wf.repository);
    git_in(&wf.repository, &["branch", "private"]);
    let init = wf.json(&["init", "--name", "demo"]);
    assert_eq!(init["upstream"], "wf/main");

    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    assert_eq!(
        git_in(&bare, &["rev-parse", "--is-bare-repository"]),
        "true"
    );
    assert_eq!(
        git_in(&bare, &["rev-parse", "main"]),
        git_in(&wf.repository, &["rev-parse", "main"])
    );
    assert_eq!(
        git_in(&bare, &["branch", "--format=%(refname:short)"]),
        "main",
        "the principal's other branches stay out"
    );
    assert_eq!(
        git_in(&wf.repository, &["remote", "get-url", "wf"]),
        bare.to_str().unwrap()
    );
    assert_eq!(
        git_in(
            &wf.repository,
            &["rev-parse", "--abbrev-ref", "main@{upstream}"]
        ),
        "wf/main"
    );
    // Pushing the principal's commits is a fast-forward of the target; a rewrite is refused.
    std::fs::write(wf.repository.join("own.txt"), "own\n").unwrap();
    git_in(&wf.repository, &["add", "own.txt"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "own"]);
    git_in(&wf.repository, &["push", "--quiet"]);
    assert_eq!(
        git_in(&bare, &["rev-parse", "main"]),
        git_in(&wf.repository, &["rev-parse", "main"])
    );
    git_in(
        &wf.repository,
        &["commit", "--amend", "--quiet", "-m", "rewritten"],
    );
    let refused = common::output(
        std::process::Command::new("git")
            .args(["push", "--force", "--quiet"])
            .current_dir(&wf.repository)
            .env_remove("GIT_CONFIG_COUNT"),
    );
    assert!(!refused.status.success());
}

#[test]
fn init_without_a_trace_founds_a_policy_that_leaves_wf_out_of_the_history() {
    use wf_core::policy::{AttributionConfig, LandingConfig, Policy, TaskReferenceConfig};

    let wf = Sandbox::new();
    wf_vcs::testing::init_repository(&wf.repository);
    let config = wf.root.path().join("config/workforce");
    std::fs::create_dir_all(&config).unwrap();
    let config = config.join("config.toml");
    std::fs::write(&config, "[commits]\nmerge_signing = \"device\"\n").unwrap();
    let init = ["init", "--name", "demo", "--without-trace"];
    let refused = wf.fail(&init);
    assert!(refused.contains("merge_signing"), "{refused}");
    assert!(!wf.repository.join(".workforce.toml").exists());

    std::fs::remove_file(&config).unwrap();
    let said = wf.run(&init);
    assert!(said.contains(".git/info/exclude"), "{said}");
    let policy = Policy::parse_to_set(&wf.run(&["policy", "show"])).unwrap();
    assert_eq!(policy.commits.attribution, AttributionConfig::Principal);
    assert_eq!(policy.merge.landing, LandingConfig::Commits);
    assert_eq!(policy.merge.task_reference, TaskReferenceConfig::Omitted);
}

#[test]
fn init_outside_a_git_repository_still_makes_the_bare_repository() {
    let wf = Sandbox::new();
    let init = wf.json(&["init", "--name", "demo"]);
    assert!(init["upstream"].is_null(), "{init}");
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let bare = wf_vcs::bare_repository(
        &wf_daemon::DataDir::new(wf.data.join("workforce")).workforce(&workforce),
    );
    assert!(bare.join("HEAD").is_file());
}

#[test]
fn check_runs_the_policys_checks_on_the_checkout_and_fails_when_one_does() {
    let wf = Sandbox::new();
    wf_vcs::testing::git_in(&wf.repository, &["init", "--quiet"]);
    wf.run(&["init", "--name", "demo"]);
    assert!(wf.run(&["check"]).contains("the policy has no checks"));

    // No sandbox is set up on the test machine.
    let config = wf.root.path().join("config").join("workforce");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), "[sandbox]\nkind = \"off\"\n").unwrap();
    let policy = wf.run(&["policy", "show"]);
    let file = wf.root.path().join("policy.toml");
    std::fs::write(
        &file,
        format!(
            "{policy}\n[[merge.check]]\nname = \"present\"\nrun = [\"/bin/sh\", \"-c\", \"test -f file.txt\"]\n\n\
             [[merge.check]]\nname = \"broken\"\nrun = [\"/bin/sh\", \"-c\", \"echo it broke; exit 3\"]\n"
        ),
    )
    .unwrap();
    wf.run(&["policy", "apply", file.to_str().unwrap()]);
    // Uncommitted, and found from a subdirectory: the checkout is checked as it is.
    std::fs::write(wf.repository.join("file.txt"), "").unwrap();
    std::fs::create_dir(wf.repository.join("src")).unwrap();

    let output = common::output(
        wf.command(&["check"])
            .current_dir(wf.repository.join("src")),
    );
    assert!(!output.status.success());
    let (stdout, stderr) = (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    );
    assert!(
        stdout.starts_with("✓ present\n✗ broken  exit status: 3\n"),
        "{stdout}"
    );
    assert!(stdout.contains("\nit broke\n"), "{stdout}");
    assert!(
        stderr.contains("1 of 2 checks did not pass: broken"),
        "{stderr}"
    );
    let log = stdout
        .lines()
        .last()
        .unwrap()
        .trim()
        .strip_prefix("log: ")
        .unwrap();
    assert_eq!(std::fs::read_to_string(log).unwrap(), "it broke\n");

    let checks = wf.json(&["check", "present"]);
    assert_eq!(checks[0]["name"], "present");
    assert_eq!(checks[0]["outcome"], "passed");
    assert!(
        wf.fail(&["check", "lint"])
            .contains("the policy has no check `lint`; it has present, broken")
    );
}

#[test]
fn items_are_found_by_words_in_title_body_and_comments() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let in_comment = wf.add(&["--title", "Plain", "--label", "bug"]);
    wf.run(&["comment", short(&in_comment), "the Packed-Refs file is odd"]);
    wf.add(&["--title", "Body", "--body", "first\nreads packed-refs here"]);
    wf.add(&["--title", "About packed-refs", "--priority", "P3"]);
    wf.add(&["--title", "Unrelated"]);

    let found = wf.json(&["task", "search", "PACKED-refs"]);
    assert_eq!(
        titles(&found_items(&found)),
        ["About packed-refs", "Body", "Plain"]
    );
    let matches = &found[2]["matches"];
    assert_eq!(matches[0]["field"], "comment");
    assert_eq!(matches[0]["by"]["label"], "@ada");
    assert_eq!(matches[0]["text"], "the Packed-Refs file is odd");
    assert_eq!(matches[0]["highlights"][0], serde_json::json!([4, 15]));
    assert!(matches[0]["comment"].is_string());
    assert_eq!(found[1]["matches"][0]["field"], "body");
    assert_eq!(found[1]["matches"][0]["text"], "reads packed-refs here");

    // Several words, all of them; and the list filters.
    assert_eq!(
        titles(&found_items(&wf.json(&[
            "task",
            "search",
            "file",
            "packed-refs"
        ]))),
        ["Plain"]
    );
    assert_eq!(
        titles(&found_items(&wf.json(&[
            "task",
            "search",
            "packed-refs",
            "--priority",
            "P3"
        ]))),
        ["About packed-refs"]
    );
    assert_eq!(
        titles(&found_items(&wf.json(&[
            "task",
            "search",
            "packed-refs",
            "--label",
            "bug"
        ]))),
        ["Plain"]
    );

    // An id finds the item; archived items only on request.
    let by_id = wf.json(&["task", "search", &format!("#{}", short(&in_comment))]);
    assert_eq!(titles(&found_items(&by_id)), ["Plain"]);
    assert_eq!(by_id[0]["matches"], serde_json::json!([]));
    wf.run(&["task", "done", short(&in_comment)]);
    wf.run(&["task", "archive", short(&in_comment)]);
    assert_eq!(wf.json(&["task", "search", "file"]), serde_json::json!([]));
    assert_eq!(
        titles(&found_items(&wf.json(&[
            "task",
            "search",
            "file",
            "--archived"
        ]))),
        ["Plain"]
    );

    let text = wf.run(&["task", "search", "packed-refs"]);
    assert!(text.contains("About packed-refs"), "{text}");
    assert!(text.contains("body: reads packed-refs here"), "{text}");
    assert_eq!(
        wf.run(&["task", "search", "nothing-like-it"]),
        "no tasks found\n"
    );
    assert!(wf.fail(&["task", "search"]).contains("QUERY"));
}

#[test]
fn archived_tasks_are_filtered_and_grouped_as_live_ones() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let bundle = wf.json(&["bundle", "add", "--title", "Parsing"]);
    let bundle = short(bundle["id"].as_str().unwrap());
    let add = |title: &str, flags: &[&str]| {
        let task = wf.add(&[&["--title", title][..], flags].concat());
        wf.run(&["task", "done", short(&task)]);
        wf.run(&["task", "archive", short(&task)]);
    };
    add(
        "Parser wanted",
        &["--label", "parser", "--priority", "P1", "--bundle", bundle],
    );
    add("Parser other", &["--label", "docs", "--priority", "P3"]);

    for filter in [
        ["--label", "parser"],
        ["--priority", "P1"],
        ["--bundle", bundle],
    ] {
        let listed = wf.json(&[&["task", "list", "--archived"][..], &filter].concat());
        assert_eq!(titles(&listed), ["Parser wanted"], "{filter:?}");
        let found = wf.json(&[&["task", "search", "parser", "--archived"][..], &filter].concat());
        assert_eq!(
            titles(&found_items(&found)),
            ["Parser wanted"],
            "{filter:?}"
        );
        // Without `--archived` they stay hidden.
        let live = wf.json(&[&["task", "list"][..], &filter].concat());
        assert_eq!(live, serde_json::json!([]), "{filter:?}");
    }

    let groups = wf.json(&["task", "list", "--archived", "--group-by", "label"]);
    let names: Vec<&str> = (groups.as_array().unwrap().iter())
        .map(|group| group["group"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["docs", "parser"]);
}

fn found_items(found: &serde_json::Value) -> serde_json::Value {
    found
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["task"].clone())
        .collect()
}

#[test]
fn status_says_when_origin_mode_has_no_usable_gh_on_this_machine() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let gh_flags = |wf: &Sandbox| -> Vec<String> {
        wf.json(&["status"])["flagged"]
            .as_array()
            .unwrap()
            .iter()
            .map(|flag| flag.as_str().unwrap().to_string())
            .filter(|flag| flag.contains("`gh`"))
            .collect()
    };
    assert_eq!(gh_flags(&wf), Vec::<String>::new(), "`local` needs no gh");

    let policy = wf.run(&["policy", "show"]);
    let origin = policy.replace(
        "mode = \"local\"\n",
        "mode = \"origin\"\nrepository = \"git@github.com:owner/repo.git\"\n",
    );
    assert_ne!(origin, policy);
    let file = wf.root.path().join("origin.toml");
    std::fs::write(&file, origin).unwrap();
    wf.run(&["policy", "apply", file.to_str().unwrap()]);
    assert_eq!(
        gh_flags(&wf),
        ["merge mode `origin` opens pull requests with `gh`, which this machine does not have"]
    );

    // A `gh` that has an account when `gh-token` is beside it, as `gh auth token` prints it.
    let gh = wf.bin.join("gh");
    std::fs::write(&gh, "#!/bin/sh\nexec /bin/cat \"${0%/gh}/gh-token\"\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        gh_flags(&wf),
        [
            "merge mode `origin` opens pull requests with `gh`, which is not logged in to GitHub \
             on this machine; `gh auth login`"
        ]
    );
    std::fs::write(wf.bin.join("gh-token"), "gho_token\n").unwrap();
    assert_eq!(gh_flags(&wf), Vec::<String>::new());
}

/// The ids `wf task list` with `filter` lists.
fn listed(wf: &Sandbox, filter: &str) -> Vec<String> {
    wf.json(&["task", "list", filter])
        .as_array()
        .unwrap()
        .iter()
        .map(|task| task["id"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn a_task_no_agent_can_take_is_listed_shown_and_flagged_as_unstaffed() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let plain = wf.add(&["--title", "Plain"]);
    let task = wf.add(&["--title", "Train", "--requires", "gpu"]);

    assert_eq!(listed(&wf, "--unstaffed"), [task.as_str()]);
    assert_eq!(listed(&wf, "--ready"), [plain.as_str()]);
    let rows = wf.run(&["task", "list"]);
    let row = rows.lines().find(|line| line.contains("Train")).unwrap();
    assert!(row.contains("(open · unstaffed)"), "{row}");
    let groups = wf.json(&["task", "list", "--group-by", "readiness"]);
    assert_eq!(groups[1]["group"], "unstaffed");
    assert_eq!(groups[1]["tasks"][0]["readiness"], "unstaffed");
    let status = wf.run(&["status"]);
    assert!(
        status.contains("\"Train\" is unstaffed: no agent offers gpu; "),
        "{status}"
    );

    let shows = |readiness: &str, flag: &str| {
        let shown = wf.json(&["task", "show", &task]);
        assert_eq!(shown["readiness"], readiness);
        let flags = shown["flags"].as_array().unwrap();
        assert!(
            flags
                .iter()
                .any(|shown| shown.as_str().unwrap().starts_with(flag)),
            "{shown}"
        );
    };
    shows("unstaffed", "unstaffed: no agent offers gpu; ");
    // Blocked, held or stranded, it keeps that readiness and still says what nobody offers.
    wf.run(&["task", "link", &task, "--depends-on", &plain]);
    shows("blocked", "no agent offers gpu; ");
    assert!(listed(&wf, "--unstaffed").is_empty());
    wf.run(&["hold"]);
    shows("held", "no agent offers gpu; ");
    wf.run(&["resume"]);
    wf.run(&["task", "cancel", &plain]);
    shows("stranded", "no agent offers gpu; ");
}
