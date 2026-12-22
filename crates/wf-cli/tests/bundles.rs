//! `wf bundle` without a daemon: bundles hold their tasks while they are not open, group and
//! filter them, and take plain comments.

mod common;

use std::os::unix::fs::PermissionsExt;

use common::{Sandbox, output, short};
use serde_json::Value;

#[test]
fn a_bundle_holds_its_tasks_until_it_is_opened_and_is_flagged_when_done_with_open_tasks() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let created = wf.json(&[
        "bundle",
        "add",
        "--draft",
        "--title",
        "Several principals",
        "--priority",
        "P1",
    ]);
    let bundle = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["state"], "draft");

    wf.add(&["--title", "Loose work", "--priority", "P0"]);
    let member = wf.add(&[
        "--title",
        "Invite flow",
        "--priority",
        "P3",
        "--bundle",
        &bundle,
    ]);
    let shown = wf.json(&["task", "show", &member]);
    assert_eq!(shown["bundle"]["id"], bundle.as_str());
    assert_eq!(shown["readiness"], "held");

    let listed = wf.json(&["task", "list", "--bundle", &bundle]);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], member.as_str());
    let groups = wf.json(&["task", "list", "--group-by", "bundle"]);
    assert!(
        groups[0]["group"]
            .as_str()
            .unwrap()
            .contains("Several principals"),
        "{groups}"
    );
    assert_eq!(groups[1]["group"], "no_bundle");

    let opened = wf.run(&["bundle", "open", &bundle, "--note", "the plan is written"]);
    assert!(opened.contains("opened bundle #"), "{opened}");
    assert_eq!(wf.json(&["task", "show", &member])["readiness"], "ready");

    let bundles = wf.json(&["bundle", "list"]);
    assert_eq!(bundles[0]["id"], bundle.as_str());
    assert_eq!(bundles[0]["progress"]["tasks"]["open"], 1);

    let detail = wf.json(&["bundle", "show", &bundle]);
    assert_eq!(detail["tasks"][0]["id"], member.as_str());
    let activity = detail["activity"].to_string();
    assert!(activity.contains("moved to open"), "{activity}");
    assert!(activity.contains("the plan is written"), "{activity}");

    let refused = wf.fail(&["comment", &bundle, "stop here", "--block"]);
    assert!(refused.contains("is a bundle"), "{refused}");
    wf.run(&["comment", &bundle, "Start with the invite"]);
    assert!(
        wf.run(&["bundle", "show", &bundle])
            .contains("Start with the invite")
    );

    wf.run(&["bundle", "done", &bundle]);
    let status = wf.json(&["status"]);
    let flagged = status["flagged"].to_string();
    assert!(flagged.contains("is open, but its bundle"), "{flagged}");
    let refused = wf.fail(&["bundle", "archive", &member]);
    assert!(refused.contains("is not a bundle"), "{refused}");
    wf.run(&["task", "edit", &member, "--no-bundle"]);
    assert!(wf.json(&["task", "show", &member])["bundle"].is_null());
    wf.run(&["bundle", "archive", &bundle]);
    assert!(wf.json(&["bundle", "list"]).as_array().unwrap().is_empty());
}

#[test]
fn a_task_written_in_the_editor_is_in_its_bundle_and_has_its_dependencies_from_its_one_event() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let bundle = wf.json(&["bundle", "add", "--draft", "--title", "Planned"]);
    let bundle = bundle["id"].as_str().unwrap().to_string();
    let first = wf.add(&["--title", "First"]);
    let editor = wf.root.path().join("editor");
    std::fs::write(
        &editor,
        format!(
            "#!/bin/sh\nprintf '+++\\ntitle = \"Second\"\\npriority = \"P2\"\\nbundle = \"{}\"\\n\
             depends_on = [\"{}\"]\\n+++\\n' > \"$1\"\n",
            short(&bundle),
            short(&first)
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let written = |wf: &Sandbox| wf.run(&["log"]).lines().count();
    let before = written(&wf);

    let mut command = wf.command(&["task", "add", "--edit", "--json"]);
    command.env_remove("VISUAL").env("EDITOR", &editor);
    let created = output(&mut command);
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    let created: Value = serde_json::from_slice(&created.stdout).unwrap();
    let second = created["data"]["id"].as_str().unwrap();

    assert_eq!(written(&wf), before + 1, "one event says it all");
    let shown = wf.json(&["task", "show", second]);
    assert_eq!(shown["bundle"]["id"], bundle.as_str());
    let first_shown = wf.json(&["task", "show", &first]);
    assert_eq!(first_shown["blocking"][0]["id"], second, "{first_shown}");

    let refused = wf.fail(&["task", "add", "--title", "Typo", "--depends-on", "zzzz"]);
    assert!(refused.contains("zzzz"), "{refused}");
    assert_eq!(written(&wf), before + 1, "a typo creates nothing");
}
