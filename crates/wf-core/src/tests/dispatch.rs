use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crate::autonomy::{Autonomy, StartMode};
use crate::crdt::SetChange;
use crate::dispatch::UnmetRequirements;
use crate::event::{AgentDefined, Change, DeviceProfile, EventBody, TaskCreated};
use crate::graph::{HeldBy, Readiness};
use crate::hold::HoldScope;
use crate::id::TaskId;
use crate::identity::AgentId;
use crate::item::TaskState;
use crate::name::{AgentName, HarnessName, Requirement};
use crate::recovery::Recovery;
use crate::session::{AgentRole, EndReason, MachineFault, SessionRole, Verdict};
use crate::state::State;
use crate::testing::*;

fn agent(name: &str, roles: &[AgentRole], capabilities: &[&str], start: StartMode) -> EventBody {
    let autonomy = Autonomy {
        start,
        ..Autonomy::default()
    };
    EventBody::AgentDefined(AgentDefined {
        name: AgentName::new(name).unwrap(),
        harness: HarnessName::new("opencode").unwrap(),
        model: None,
        instructions: None,
        capabilities: capabilities
            .iter()
            .map(|name| Requirement::new(*name).unwrap())
            .collect(),
        roles: roles
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .try_into()
            .unwrap(),
        autonomy,
    })
}

fn profile(hardware: &str, agents: &[(&str, u32)], max_sessions: u32) -> EventBody {
    EventBody::DeviceProfile(DeviceProfile {
        name: "laptop".into(),
        hardware: hardware.into(),
        agents: agents
            .iter()
            .map(|(name, sessions)| (AgentName::new(*name).unwrap(), *sessions))
            .collect::<BTreeMap<_, _>>(),
        max_sessions,
    })
}

fn task_requiring(title: &str, requires: &[&str]) -> EventBody {
    let EventBody::TaskCreated(created) = create(title) else {
        unreachable!()
    };
    EventBody::TaskCreated(TaskCreated {
        requires: requires
            .iter()
            .map(|name| Requirement::new(*name).unwrap())
            .collect(),
        ..created
    })
}

struct Scene {
    fixture: Fixture,
    state: State,
    clock: u64,
    coder: AgentId,
}

impl Scene {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let state = fixture.state();
        let coder = AgentId {
            principal: fixture.founder.key(),
            name: AgentName::new("coder").unwrap(),
        };
        Self {
            fixture,
            state,
            clock: 2_000,
            coder,
        }
    }

    fn apply(&mut self, body: EventBody) -> crate::event::Event {
        self.clock += 1;
        self.fixture.apply(&mut self.state, 0, self.clock, body)
    }

    fn device(&self) -> crate::identity::DeviceKey {
        self.fixture.devices[0].key()
    }

    fn offered(&self) -> Vec<String> {
        self.state
            .dispatchable(self.device(), &self.coder, &BTreeSet::new())
            .iter()
            .map(|item| item.title().to_string())
            .collect()
    }

    fn task(&self, id: TaskId) -> &crate::item::Task {
        self.state.task_including_archived(id).unwrap()
    }

    fn readiness(&self, id: TaskId) -> Option<Readiness> {
        self.state
            .readiness(&self.state.dependency_graph(), self.task(id))
    }

    /// What `wf` says nobody meets of the requirements of the task.
    fn unmet(&self, id: TaskId) -> Option<String> {
        self.state
            .unmet_requirements(self.task(id))
            .as_ref()
            .map(UnmetRequirements::to_string)
    }
}

fn worker(name: &str, capabilities: &[&str]) -> EventBody {
    agent(name, &[AgentRole::Work], capabilities, StartMode::Auto)
}

#[test]
fn a_task_is_unstaffed_until_an_agent_or_a_device_offers_what_it_requires() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(task_requiring("train", &["gpu"])).id().into();
    let plain: TaskId = scene.apply(create("plain")).id().into();
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));
    assert_eq!(scene.unmet(task).unwrap(), "no agent offers gpu");
    assert_eq!(
        scene.readiness(plain),
        Some(Readiness::Ready),
        "nothing required, also without agents"
    );
    let ready: Vec<TaskId> = scene.state.ready_tasks().iter().map(|t| t.id()).collect();
    assert_eq!(ready, [plain]);

    // The hardware of the device, only with an agent on it.
    scene.apply(profile("gpu", &[], 1));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));
    scene.apply(worker("coder", &[]));
    scene.apply(profile("gpu", &[("coder", 1)], 1));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready));
    assert_eq!(scene.unmet(task), None);
    scene.apply(profile("", &[("coder", 1)], 1));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));

    // A capability of the agent.
    scene.apply(worker("coder", &["gpu"]));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready));
    scene.apply(worker("coder", &[]));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));

    let gpu = Requirement::new("gpu").unwrap();
    let removal = scene.task(task).requires().removal(&gpu);
    scene.apply(edit(task, Change::Requires(removal)));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready));
    scene.apply(edit(task, Change::Requires(SetChange::Add(gpu))));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));
}

#[test]
fn only_hosted_agents_with_the_work_role_staff_a_task_and_manual_or_busy_ones_do_too() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(task_requiring("port", &["rust"])).id().into();
    scene.apply(worker("coder", &["rust"]));
    assert_eq!(
        scene.readiness(task),
        Some(Readiness::Unstaffed),
        "no device hosts it"
    );
    // A device that does not host it yet could take the task with it, which `wf status` advises.
    assert_eq!(scene.offered(), ["port"]);

    scene.apply(profile("", &[("coder", 1)], 1));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready));
    scene.apply(agent(
        "coder",
        &[AgentRole::Review],
        &["rust"],
        StartMode::Auto,
    ));
    assert_eq!(
        scene.readiness(task),
        Some(Readiness::Unstaffed),
        "without the work role"
    );
    scene.apply(agent(
        "coder",
        &[AgentRole::Work],
        &["rust"],
        StartMode::Manual,
    ));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready), "manual");

    let other: TaskId = scene.apply(create("other")).id().into();
    scene.apply(start_session("coder", other));
    assert!(
        !scene.state.has_free_slot(scene.device(), &scene.coder),
        "the only slot is taken"
    );
    assert_eq!(scene.readiness(task), Some(Readiness::Ready), "busy");
}

#[test]
fn requirements_met_only_by_different_agents_or_devices_are_not_met() {
    let mut scene = Scene::new();
    scene.fixture = Fixture::new(2);
    scene.state = scene.fixture.state();
    let task: TaskId = scene
        .apply(task_requiring("both", &["rust", "gpu"]))
        .id()
        .into();
    assert_eq!(scene.unmet(task).unwrap(), "no agent offers gpu or rust");
    scene.apply(worker("coder", &["rust"]));
    scene.apply(worker("trainer", &["gpu"]));
    scene.apply(profile("", &[("coder", 1)], 1));
    assert_eq!(
        scene.unmet(task).unwrap(),
        "no agent offers gpu",
        "only what is missing is named"
    );
    scene.apply(profile("", &[("coder", 1), ("trainer", 1)], 2));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));
    assert_eq!(
        scene.unmet(task).unwrap(),
        "no agent offers gpu and rust together"
    );

    // Another device has the gpu, but does not host the agent that has the rest.
    scene.clock += 1;
    let gpu_box = |agents| profile("gpu", agents, 1);
    let (clock, fixture) = (scene.clock, &scene.fixture);
    fixture.apply(&mut scene.state, 1, clock, gpu_box(&[("trainer", 1)]));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));
    fixture.apply(&mut scene.state, 1, clock + 1, gpu_box(&[("coder", 1)]));
    assert_eq!(scene.readiness(task), Some(Readiness::Ready));
}

#[test]
fn unstaffed_takes_the_place_of_ready_only() {
    let mut scene = Scene::new();
    scene.apply(worker("coder", &[]));
    let task: TaskId = scene.apply(task_requiring("train", &["gpu"])).id().into();
    let unmet = Some("no agent offers gpu".to_string());
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));

    // Started by hand, it is claimed.
    let session = scene.apply(start_session("coder", task)).id().into();
    assert_eq!(scene.readiness(task), Some(Readiness::Claimed));
    assert_eq!(scene.unmet(task), unmet);
    scene.apply(end_session(session, EndReason::Released));
    assert_eq!(scene.readiness(task), Some(Readiness::Unstaffed));

    let first: TaskId = scene.apply(create("first")).id().into();
    scene.apply(depends_on(task, first));
    assert_eq!(scene.readiness(task), Some(Readiness::Blocked));
    assert_eq!(scene.unmet(task), unmet);

    scene.apply(place_hold(HoldScope::Workforce));
    assert_eq!(
        scene.readiness(task),
        Some(Readiness::Held(HeldBy::Workforce))
    );
    assert_eq!(scene.unmet(task), unmet);

    scene.apply(moved(first, TaskState::Cancelled));
    assert_eq!(scene.readiness(task), Some(Readiness::Stranded));
    assert_eq!(scene.unmet(task), unmet);

    scene.apply(moved(task, TaskState::Draft));
    assert_eq!(scene.readiness(task), None, "only open tasks have one");
}

#[test]
fn an_agent_is_offered_the_ready_items_most_urgent_first() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(create("first"));
    scene.apply(create("second"));
    let mut urgent = create("urgent");
    if let EventBody::TaskCreated(created) = &mut urgent {
        created.priority = Some(crate::item::Priority::P0);
    }
    scene.apply(urgent);
    assert_eq!(scene.offered(), ["urgent", "first", "second"]);
}

#[test]
fn requirements_are_met_by_capabilities_or_hardware() {
    let mut scene = Scene::new();
    scene.apply(agent(
        "coder",
        &[AgentRole::Work],
        &["rust"],
        StartMode::Auto,
    ));
    scene.apply(profile("macos aarch64, 8 cpus", &[("coder", 1)], 1));
    scene.apply(task_requiring("needs rust", &["rust"]));
    scene.apply(task_requiring("needs a gpu", &["gpu"]));
    scene.apply(task_requiring("needs macos", &["macos"]));
    scene.apply(task_requiring("needs both", &["rust", "macos"]));
    scene.apply(task_requiring("needs nothing", &[]));
    let mut offered = scene.offered();
    offered.sort();
    assert_eq!(
        offered,
        ["needs both", "needs macos", "needs nothing", "needs rust"]
    );

    scene.apply(profile("linux x86_64, gpu", &[("coder", 1)], 1));
    let mut offered = scene.offered();
    offered.sort();
    assert_eq!(offered, ["needs a gpu", "needs nothing", "needs rust"]);
}

#[test]
fn an_item_a_session_holds_is_not_offered() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let task = scene.apply(create("work"));
    scene.apply(start_session("coder", task.id().into()));
    assert!(scene.offered().is_empty());
}

#[test]
fn sessions_that_do_not_finish_are_retried_as_the_recovery_level_says() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let twice: TaskId = scene.apply(create("released twice")).id().into();
    let thrice: TaskId = scene.apply(create("fails three times")).id().into();
    let interrupted: TaskId = scene.apply(create("interrupted")).id().into();
    let fragile: TaskId = scene.apply(create("fragile")).id().into();
    scene.apply(edit(
        fragile,
        crate::event::Change::RecoveryLevel(Some("none".parse().unwrap())),
    ));
    scene.apply(create("untouched"));

    let end = |scene: &mut Scene, item: TaskId, reason: EndReason| {
        let session = scene.apply(start_session("coder", item)).id().into();
        scene.apply(end_session(session, reason));
    };
    end(&mut scene, twice, EndReason::Released);
    end(&mut scene, twice, EndReason::TimedOut);
    for _ in 0..3 {
        end(&mut scene, thrice, EndReason::Failed);
        end(&mut scene, interrupted, EndReason::Interrupted);
    }
    end(&mut scene, fragile, EndReason::Failed);

    let mut offered = scene.offered();
    offered.sort();
    assert_eq!(offered, ["interrupted", "released twice", "untouched"]);
    assert_eq!(
        scene.state.recovery(twice, &SessionRole::Work),
        Recovery::Retry { failures: 2 }
    );
    assert!(matches!(
        scene.state.recovery(thrice, &SessionRole::Work),
        Recovery::WaitsForPrincipal { failures: 3, .. }
    ));

    // Anything the principal does to the item starts its level again.
    scene.apply(comment(
        thrice,
        "the tests need a database; use the docker one",
    ));
    assert_eq!(
        scene.state.recovery(thrice, &SessionRole::Work),
        Recovery::Fresh
    );
    assert!(scene.offered().contains(&"fails three times".to_string()));
}

#[test]
fn sessions_the_machine_ended_are_not_attempts() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let task: TaskId = scene.apply(create("stranded")).id().into();
    scene.apply(edit(
        task,
        crate::event::Change::RecoveryLevel(Some("none".parse().unwrap())),
    ));
    for fault in [
        MachineFault::LoginLapsed,
        MachineFault::NoSpace,
        MachineFault::HarnessUnreachable,
    ] {
        let session = scene.apply(start_session("coder", task)).id().into();
        scene.apply(end_session(session, EndReason::MachineFault(fault)));
        assert_eq!(
            scene.state.recovery(task, &SessionRole::Work),
            Recovery::Fresh,
            "{fault:?}"
        );
    }
    assert_eq!(scene.offered(), ["stranded"]);
}

#[test]
fn sessions_that_lost_their_claim_are_not_attempts() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let task: TaskId = scene.apply(create("contested")).id().into();
    scene.apply(edit(
        task,
        crate::event::Change::RecoveryLevel(Some("none".parse().unwrap())),
    ));
    for reason in [EndReason::LeaseExpired, EndReason::Outclaimed] {
        let session = scene.apply(start_session("coder", task)).id().into();
        scene.apply(end_session(session, reason));
        assert_eq!(
            scene.state.recovery(task, &SessionRole::Work),
            Recovery::Fresh,
            "{reason:?}"
        );
    }
    assert_eq!(scene.offered(), ["contested"]);
}

#[test]
fn a_slot_is_free_while_neither_the_device_nor_the_agent_is_full() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let device = scene.device();
    let coder = scene.coder.clone();
    assert!(
        !scene.state.has_free_slot(device, &coder),
        "no profile yet, so no agents are hosted"
    );
    scene.apply(profile("", &[("coder", 2)], 2));
    assert!(scene.state.has_free_slot(device, &coder));
    let first: TaskId = scene.apply(create("one")).id().into();
    let second: TaskId = scene.apply(create("two")).id().into();
    scene.apply(start_session("coder", first));
    assert!(scene.state.has_free_slot(device, &coder));
    scene.apply(start_session("coder", second));
    assert!(!scene.state.has_free_slot(device, &coder));

    scene.apply(profile("", &[("coder", 5)], 2));
    assert!(
        !scene.state.has_free_slot(device, &coder),
        "the device is full"
    );
}

#[test]
fn only_hosted_auto_agents_are_started_by_the_dispatcher() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(agent("manual", &[AgentRole::Work], &[], StartMode::Manual));
    scene.apply(agent("elsewhere", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(profile("", &[("coder", 1), ("manual", 1)], 2));
    let hosted: Vec<String> = scene
        .state
        .auto_agents(scene.device())
        .iter()
        .map(|(id, _)| id.name.to_string())
        .collect();
    assert_eq!(hosted, ["coder"]);
}

#[test]
fn a_diagnosis_comes_between_a_failure_and_the_next_attempt() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(agent(
        "doctor",
        &[AgentRole::Diagnose],
        &["review"],
        StartMode::Auto,
    ));
    let doctor = AgentId {
        principal: scene.fixture.founder.key(),
        name: AgentName::new("doctor").unwrap(),
    };
    let item: TaskId = scene.apply(create("flaky")).id().into();
    scene.apply(edit(
        item,
        crate::event::Change::RecoveryLevel(Some("diagnose".parse().unwrap())),
    ));
    let work: crate::id::SessionId = scene.apply(start_session("coder", item)).id().into();
    scene.apply(end_session(work, EndReason::Failed));

    assert!(matches!(
        scene.state.recovery(item, &SessionRole::Work),
        Recovery::Diagnose { failures: 1, .. }
    ));
    assert!(scene.offered().is_empty(), "no work before the diagnosis");
    assert_eq!(
        scene
            .state
            .diagnosable(scene.device(), &doctor, &BTreeSet::new()),
        [item]
    );
    assert!(
        scene
            .state
            .diagnosable(scene.device(), &scene.coder, &BTreeSet::new())
            .is_empty(),
        "the coder lacks the capability"
    );

    let diagnosis: crate::id::SessionId = scene
        .apply(start_session_as("doctor", item, SessionRole::Diagnose))
        .id()
        .into();
    assert!(
        scene
            .state
            .diagnosable(scene.device(), &doctor, &BTreeSet::new())
            .is_empty(),
        "one diagnosis at a time"
    );
    scene.apply(end_session(diagnosis, EndReason::Diagnosed));
    assert_eq!(
        scene.state.recovery(item, &SessionRole::Work),
        Recovery::Retry { failures: 1 }
    );
    assert_eq!(scene.offered(), ["flaky"]);

    let again: crate::id::SessionId = scene.apply(start_session("coder", item)).id().into();
    scene.apply(end_session(again, EndReason::Released));
    assert!(matches!(
        scene.state.recovery(item, &SessionRole::Work),
        Recovery::WaitsForPrincipal { failures: 2, .. }
    ));
}

fn with_priority(body: EventBody, priority: crate::item::Priority) -> EventBody {
    let EventBody::TaskCreated(created) = body else {
        unreachable!()
    };
    EventBody::TaskCreated(TaskCreated {
        priority: Some(priority),
        ..created
    })
}

impl Scene {
    /// Works on the item in a session that ends as `reason`.
    fn work(&mut self, item: TaskId, reason: EndReason) {
        let session = self.apply(start_session("coder", item)).id().into();
        self.apply(end_session(session, reason));
    }

    /// Submits the item and has its review send it back with an open change request.
    fn send_back(&mut self, item: TaskId) {
        self.send_back_with(item, change_request(item, "add a test"));
    }

    fn send_back_with(&mut self, item: TaskId, open_comment: EventBody) {
        self.work(item, EndReason::Submitted);
        self.apply(open_comment);
        self.apply(verdict(item, None, Verdict::RequestChanges));
    }
}

#[test]
fn work_sent_back_by_review_goes_before_older_untouched_work() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(create_reviewed("untouched", "standard"));
    let sent_back: TaskId = scene
        .apply(create_reviewed("sent back", "standard"))
        .id()
        .into();
    scene.send_back(sent_back);
    assert_eq!(scene.offered(), ["sent back", "untouched"]);
}

#[test]
fn started_work_goes_before_older_untouched_work_and_after_work_sent_back() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(create_reviewed("untouched", "standard"));
    let started: TaskId = scene
        .apply(create_reviewed("released", "standard"))
        .id()
        .into();
    let sent_back: TaskId = scene
        .apply(create_reviewed("sent back", "standard"))
        .id()
        .into();
    scene.work(started, EndReason::Released);
    scene.send_back(sent_back);
    assert_eq!(scene.offered(), ["sent back", "released", "untouched"]);
}

#[test]
fn within_a_group_fewer_unchecked_steps_go_first_then_more_checked_ones() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(create_with_body(
        "three to do",
        "- [ ] a\n- [ ] b\n- [ ] c\n",
    ));
    scene.apply(create_with_body("one to do", "- [ ] a\n"));
    let barely: TaskId = scene
        .apply(create_with_body("started, one to do", "- [ ] a\n"))
        .id()
        .into();
    let mostly: TaskId = scene
        .apply(create_with_body(
            "started, one to do of three",
            "- [x] a\n- [x] b\n- [ ] c\n",
        ))
        .id()
        .into();
    let long: TaskId = scene
        .apply(create_with_body("started, two to do", "- [ ] a\n- [ ] b\n"))
        .id()
        .into();
    for item in [barely, mostly, long] {
        scene.work(item, EndReason::Released);
    }
    assert_eq!(
        scene.offered(),
        [
            "started, one to do of three",
            "started, one to do",
            "started, two to do",
            "one to do",
            "three to do",
        ]
    );
}

#[test]
fn priority_goes_before_how_far_the_work_got() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let sent_back: TaskId = scene
        .apply(with_priority(
            create_reviewed("sent back", "standard"),
            crate::item::Priority::P3,
        ))
        .id()
        .into();
    scene.send_back(sent_back);
    scene.apply(with_priority(create("urgent"), crate::item::Priority::P0));
    assert_eq!(scene.offered(), ["urgent", "sent back"]);
}

#[test]
fn work_sent_back_with_an_open_check_failure_goes_before_older_untouched_work() {
    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    scene.apply(create_reviewed("untouched", "standard"));
    let sent_back: TaskId = scene
        .apply(create_reviewed("sent back", "standard"))
        .id()
        .into();
    scene.send_back_with(sent_back, check_failure(sent_back, "cargo test"));
    assert_eq!(scene.offered(), ["sent back", "untouched"]);
}

#[test]
fn the_priority_of_a_bundle_goes_before_the_priority_of_its_members() {
    use crate::item::Priority;

    let mut scene = Scene::new();
    scene.apply(agent("coder", &[AgentRole::Work], &[], StartMode::Auto));
    let first = scene
        .apply(EventBody::BundleCreated(crate::event::BundleCreated {
            title: "urgent bundle".into(),
            body: String::new(),
            priority: Some(Priority::P1),
            target: None,
            state: BundleState::Open,
        }))
        .id()
        .into();
    let last = scene
        .apply(EventBody::BundleCreated(crate::event::BundleCreated {
            title: "later bundle".into(),
            body: String::new(),
            priority: Some(Priority::P3),
            target: None,
            state: BundleState::Open,
        }))
        .id()
        .into();
    let low: TaskId = scene
        .apply(with_priority(create("low in urgent bundle"), Priority::P3))
        .id()
        .into();
    let high: TaskId = scene
        .apply(with_priority(create("high in later bundle"), Priority::P0))
        .id()
        .into();
    scene.apply(with_priority(create("loose"), Priority::P2));
    scene.apply(put_in_bundle(low, Some(first)));
    scene.apply(put_in_bundle(high, Some(last)));
    assert_eq!(
        scene.offered(),
        ["low in urgent bundle", "loose", "high in later bundle"]
    );

    // A bundle that is not open holds its members.
    scene.apply(bundle_moved(first, BundleState::Draft));
    assert_eq!(scene.offered(), ["loose", "high in later bundle"]);
}
