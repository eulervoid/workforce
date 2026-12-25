//! `wf hold` and `wf resume` without a daemon: what stands, and what the items read.

mod common;

use common::Sandbox;

#[test]
fn holds_are_placed_and_lifted_by_scope_and_open_items_read_held_under_a_workforce_hold() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    let item = wf.add(&["--title", "Some work"]);

    let held = wf.run(&["hold", "--note", "the release is cut"]);
    assert!(held.contains("held the workforce"), "{held}");
    let listed = wf.json(&["task", "list", "--held"]);
    assert_eq!(listed[0]["id"], item.as_str());
    assert_eq!(listed[0]["readiness"], "held");
    assert!(
        wf.json(&["task", "list", "--ready"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    let status = wf.run(&["status"]);
    assert!(
        status.contains("held: the workforce by @")
            && status.contains("(`wf resume` lifts it): the release is cut"),
        "{status}"
    );
    assert!(
        status.contains("next: work here is held: `wf resume` lets it go on"),
        "{status}"
    );

    let on_device = wf.run(&["hold", "--device"]);
    // The command it names lifts that hold, which `wf resume` alone does not.
    let device = wf.json(&["status"])["holds"][1]["name"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        on_device.trim(),
        format!("held device {device}; `wf resume --device {device}` lets work go on")
    );
    let holds = wf.json(&["status"])["holds"].clone();
    assert_eq!(holds[0]["scope"], "workforce");
    assert_eq!(holds[0]["note"], "the release is cut");
    assert_eq!(holds[1]["scope"], "device");
    assert!(holds[1]["device"].is_string(), "{holds}");
    let resumed = wf.run(&["resume"]);
    assert!(
        resumed.contains("lifted the hold on the workforce"),
        "{resumed}"
    );
    // What is left names the command that lifts it.
    let status = wf.run(&["status"]);
    assert!(status.contains("(`wf resume --device "), "{status}");
    assert!(
        status.contains("next: work here is held: `wf resume --device "),
        "{status}"
    );
    assert!(
        resumed.contains("work here stays held by the hold on device"),
        "{resumed}"
    );
    assert_eq!(wf.json(&["task", "show", &item])["readiness"], "ready");
    assert!(
        wf.run(&["resume"])
            .contains("no hold on the workforce stands")
    );
    assert!(
        wf.run(&["resume", "--device", &device])
            .contains("lifted the hold on device")
    );

    let unknown = wf.fail(&["hold", "--device", "nowhere"]);
    assert!(
        unknown.contains("there is no device `nowhere`"),
        "{unknown}"
    );
    let log = wf.run(&["log"]);
    assert!(log.contains("workforce held: the release is cut"), "{log}");
    assert!(log.contains("HoldLifted"), "{log}");
}
