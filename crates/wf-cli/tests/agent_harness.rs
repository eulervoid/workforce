//! `wf agent add` and `edit` refuse what no session could run with, and `edit` clears what was set.

mod common;

use common::Sandbox;

fn sandbox() -> Sandbox {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    wf
}

#[test]
fn a_typo_in_the_harness_is_refused_with_the_closest_known_one() {
    let wf = sandbox();
    let error = wf.fail(&["agent", "add", "coder", "--harness", "claud-code"]);
    assert!(error.contains("did you mean `claude-code`?"), "{error}");
    assert!(error.contains("`opencode`"), "{error}");
    assert!(wf.json(&["agent", "list"]).as_array().unwrap().is_empty());
}

#[test]
fn an_unknown_harness_is_defined_with_a_warning_and_marked_in_the_list() {
    let wf = sandbox();
    let defined = wf.run(&[
        "agent",
        "add",
        "coder",
        "--harness",
        "elsewhere",
        "--harness-unknown-here",
    ]);
    assert!(defined.contains("warning:"), "{defined}");
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents[0]["harness_startable_here"], false);
    assert!(wf.run(&["agent", "list"]).contains("not startable here"));
}

#[test]
fn edit_refuses_an_unknown_harness_but_keeps_a_known_one() {
    let wf = sandbox();
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let error = wf.fail(&["agent", "edit", "coder", "--harness", "claud-code"]);
    assert!(error.contains("did you mean `claude-code`?"), "{error}");
    wf.run(&["agent", "edit", "coder", "--model", "deep"]);
    wf.run(&["agent", "edit", "coder", "--harness", "opencode"]);
    let agents = wf.json(&["agent", "list"]);
    assert_eq!(agents[0]["harness"], "opencode");
    assert_eq!(agents[0]["harness_startable_here"], true);
}

#[test]
fn an_empty_model_and_no_time_to_run_are_refused() {
    let wf = sandbox();
    for flags in [["--model", ""], ["--model", " "], ["--max-duration", "0s"]] {
        let mut add = vec!["agent", "add", "coder", "--harness", "claude-code"];
        add.extend(flags);
        let error = wf.fail(&add);
        assert!(error.contains(flags[0]), "{error}");
    }
    assert!(wf.json(&["agent", "list"]).as_array().unwrap().is_empty());

    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    wf.fail(&["agent", "edit", "coder", "--model", ""]);
    wf.fail(&["agent", "edit", "coder", "--max-duration", "0s"]);
}

#[test]
fn edit_clears_the_model_the_capabilities_and_the_maximum_duration() {
    let wf = sandbox();
    let coder = |wf: &Sandbox| wf.json(&["agent", "list"])[0].clone();
    wf.run(&["agent", "add", "coder", "--harness", "claude-code"]);
    let plain = coder(&wf);
    wf.run(&[
        "agent",
        "edit",
        "coder",
        "--model",
        "deep",
        "--capability",
        "rust",
        "--max-duration",
        "1h",
    ]);
    let set = coder(&wf);
    assert_ne!(set, plain);

    wf.run(&["agent", "edit", "coder", "--no-model"]);
    let without_model = coder(&wf);
    assert_eq!(without_model["model"], plain["model"]);
    assert_eq!(without_model["capabilities"], set["capabilities"]);
    wf.run(&[
        "agent",
        "edit",
        "coder",
        "--no-capabilities",
        "--no-max-duration",
    ]);
    assert_eq!(coder(&wf), plain);

    let error = wf.fail(&["agent", "edit", "coder", "--model", "deep", "--no-model"]);
    assert!(error.contains("cannot be used with"), "{error}");
}
