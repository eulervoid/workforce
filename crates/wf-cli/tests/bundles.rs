//! `wf bundle` without a daemon: bundles hold their tasks while they are not open, group and
//! filter them, and take plain comments.

mod common;

use common::Sandbox;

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
