//! What the commands say of a session and its work when they are on another machine.

mod common;

use common::store::Store;
use common::{Sandbox, short};
use wf_core::event::{DeviceProfile, EventBody};
use wf_core::id::{HashId, SessionId, TaskId};
use wf_core::identity::DeviceSigner;
use wf_core::session::{CommitId, EndReason};
use wf_core::testing::{end_session, start_session, submit_session};
use wf_vcs::testing::git_in;

/// A workforce in a git repository with a task whose session runs on `vm`, another machine of
/// the principal.
struct Elsewhere {
    wf: Sandbox,
    vm: DeviceSigner,
    task: String,
    session: SessionId,
}

impl Elsewhere {
    fn new() -> Self {
        let wf = Sandbox::new();
        git_in(&wf.repository, &["init", "--quiet", "-b", "main"]);
        wf_vcs::testing::set_identity(&wf.repository);
        git_in(
            &wf.repository,
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        );
        wf.run(&["init", "--name", "demo"]);
        wf.run(&["agent", "add", "coder", "--harness", "opencode"]);
        let task = wf.add(&["--title", "Runs elsewhere"]);
        let id: TaskId = task.parse().unwrap();
        let mut store = Store::open(&wf);
        let vm = store.bind_another_device();
        store.on(
            &vm,
            EventBody::DeviceProfile(DeviceProfile {
                name: "vm".into(),
                hardware: Default::default(),
                max_sessions: 1,
                agents: Default::default(),
            }),
        );
        let session = store.on(&vm, start_session("coder", id)).id().into();
        drop(store);
        Self {
            wf,
            vm,
            task,
            session,
        }
    }

    fn write_on_vm(&self, body: EventBody) {
        Store::open(&self.wf).on(&self.vm, body);
    }
}

#[test]
fn a_session_of_another_machine_is_shown_with_it_and_stop_says_what_works_from_here() {
    let elsewhere = Elsewhere::new();
    let session = elsewhere.session.short();
    let shown = elsewhere.wf.run(&["session", "show", &session]);
    assert!(shown.contains("  machine  vm\n"), "{shown}");
    assert_eq!(
        elsewhere.wf.json(&["session", "show", &session])["device"],
        "vm"
    );

    let refused = elsewhere.wf.fail(&["session", "stop", &session]);
    assert!(refused.contains("runs on vm"), "{refused}");
    let cancel = format!("wf task cancel {}", short(&elsewhere.task));
    assert!(refused.contains(&cancel), "{refused}");

    elsewhere.write_on_vm(end_session(elsewhere.session, EndReason::Released));
    let refused = elsewhere.wf.fail(&["session", "stop", &session]);
    assert!(refused.contains("ran on vm and has ended"), "{refused}");
    assert!(!refused.contains("cancel"), "{refused}");
}

#[test]
fn checkout_names_the_machine_that_still_has_the_work() {
    let elsewhere = Elsewhere::new();
    let checkout = ["task", "checkout", short(&elsewhere.task)];
    let refused = elsewhere.wf.fail(&checkout);
    assert!(
        refused.contains("is still only on vm, where its session runs"),
        "{refused}"
    );

    let commit = CommitId::Git("a8d4948400000000000000000000000000000000".parse().unwrap());
    elsewhere.write_on_vm(submit_session(elsewhere.session, commit));
    let refused = elsewhere.wf.fail(&checkout);
    assert!(refused.contains("is still only on vm\n"), "{refused}");
    assert!(refused.contains("it arrives once"), "{refused}");
}

#[test]
fn checkout_of_a_task_nobody_worked_on_says_that_there_is_no_work() {
    let elsewhere = Elsewhere::new();
    let untouched = elsewhere.wf.add(&["--title", "Not begun"]);
    let refused = elsewhere.wf.fail(&["task", "checkout", short(&untouched)]);
    assert!(refused.contains("has no work yet"), "{refused}");
}

#[test]
fn going_back_without_an_earlier_checkout_says_so() {
    let elsewhere = Elsewhere::new();
    let refused = elsewhere.wf.fail(&["task", "checkout", "-"]);
    assert!(
        refused.contains("there is nothing to go back to"),
        "{refused}"
    );
    assert!(!refused.contains("pathspec"), "{refused}");
}
