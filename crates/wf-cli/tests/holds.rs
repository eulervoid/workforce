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
    let listed = wf.json(&["item", "list", "--held"]);
    assert_eq!(listed[0]["id"], item.as_str());
    assert_eq!(listed[0]["readiness"], "held");
    assert!(
        wf.json(&["item", "list", "--ready"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    let on_device = wf.run(&["hold", "--device"]);
    assert!(on_device.contains("held device"), "{on_device}");
    let resumed = wf.run(&["resume"]);
    assert!(
        resumed.contains("lifted the hold on the workforce"),
        "{resumed}"
    );
    assert!(
        resumed.contains("work here stays held by the hold on device"),
        "{resumed}"
    );
    assert_eq!(wf.json(&["item", "show", &item])["readiness"], "ready");
    assert!(
        wf.run(&["resume"])
            .contains("no hold on the workforce stands")
    );
    assert!(
        wf.run(&["resume", "--device"])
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
