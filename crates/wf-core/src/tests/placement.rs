use std::collections::{BTreeMap, BTreeSet};

use crate::autonomy::{Autonomy, StartMode};
use crate::claims::Presence;
use crate::event::{AgentDefined, DeviceProfile, EventBody, SessionEnded, TaskCreated};
use crate::graph::Blocked;
use crate::id::{CommentId, EventId, SessionId, TaskId};
use crate::identity::DeviceKey;
use crate::item::TaskState;
use crate::name::{AgentName, HarnessName, Requirement, ReviewStepName};
use crate::placement::{Placement, RANK_DELAY, Turn, rendezvous};
use crate::session::{AgentRole, CommitId, EndReason, SessionRole};
use crate::state::State;
use crate::testing::*;

fn auto_agent(name: &str, roles: &[AgentRole], capabilities: &[&str]) -> EventBody {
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
        autonomy: Autonomy {
            start: StartMode::Auto,
            ..Autonomy::default()
        },
    })
}

fn profile(hardware: &str, max_sessions: u32) -> EventBody {
    EventBody::DeviceProfile(DeviceProfile {
        name: "laptop".into(),
        hardware: hardware.into(),
        agents: ["coder", "reviewer", "boss"]
            .into_iter()
            .map(|name| (AgentName::new(name).unwrap(), 1))
            .collect::<BTreeMap<_, _>>(),
        max_sessions,
    })
}

fn commit(byte: u8) -> CommitId {
    let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
    CommitId::Git(text.parse().unwrap())
}

/// Three devices of one principal, each hosting `coder`, `reviewer` and the supervisor `boss`
/// with a session each.
struct Scene {
    fixture: Fixture,
    state: State,
    clock: u64,
}

impl Scene {
    fn new() -> Self {
        let fixture = Fixture::new(3);
        let state = fixture.state();
        let mut scene = Self {
            fixture,
            state,
            clock: 2_000,
        };
        scene.apply(0, auto_agent("coder", &[AgentRole::Work], &[]));
        scene.apply(0, auto_agent("reviewer", &[AgentRole::Review], &["review"]));
        scene.apply(0, auto_agent("boss", &[AgentRole::Supervise], &[]));
        for device in 0..3 {
            scene.apply(device, profile("linux x86_64", 2));
        }
        scene
    }

    fn apply(&mut self, device: usize, body: EventBody) -> crate::event::Event {
        self.clock += 1;
        self.fixture
            .apply(&mut self.state, device, self.clock, body)
    }

    fn device(&self, index: usize) -> DeviceKey {
        self.fixture.devices[index].key()
    }

    /// The placement as the daemon on device `here` sees it, with every device present.
    fn placement(&self, here: usize) -> Placement {
        let presence = Presence::new(self.clock, []);
        self.state
            .placement(self.device(here), &presence, self.clock)
    }

    /// The devices that could take `item` in `role`, best first, after checking that every
    /// device ranks them alike.
    fn ranked(&self, item: TaskId, role: &SessionRole) -> Vec<DeviceKey> {
        let ranked = self.placement(0).ranked(item, role).to_vec();
        for here in 1..3 {
            assert_eq!(
                self.placement(here).ranked(item, role),
                ranked,
                "device {here}"
            );
        }
        ranked
    }

    /// A work session of `coder` on device `device` that is interrupted, which costs no attempt.
    fn interrupted_on(&mut self, device: usize, item: TaskId) {
        let session: SessionId = self.apply(device, start_session("coder", item)).id().into();
        self.apply(device, end_session(session, EndReason::Interrupted));
    }
}

/// One task of each kind of session an agent can be offered: ready work, work waiting for a review,
/// a task with a blocker that mentions no one, and one whose failed work waits for a diagnosis.
#[test]
fn an_agent_is_offered_only_the_sessions_of_its_roles() {
    let mut scene = Scene::new();
    scene.apply(0, create("ready"));
    let reviewed: TaskId = scene
        .apply(0, create_reviewed("reviewed", "light"))
        .id()
        .into();
    let work: SessionId = scene.apply(0, start_session("coder", reviewed)).id().into();
    scene.apply(0, moved(reviewed, TaskState::Review));
    scene.apply(0, submit_session(work, commit(1)));
    let blocked: TaskId = scene.apply(0, create("blocked")).id().into();
    scene.apply(0, blocker(blocked, "which crate?"));
    let failed: TaskId = scene.apply(0, create("failed")).id().into();
    scene.apply(
        0,
        edit(
            failed,
            crate::event::Change::RecoveryLevel(Some("diagnose".parse().unwrap())),
        ),
    );
    let attempt: SessionId = scene.apply(0, start_session("coder", failed)).id().into();
    scene.apply(0, end_session(attempt, EndReason::Failed));

    let mut offered = |roles: &[AgentRole]| -> Vec<AgentRole> {
        // `reviewer` did none of the work and can do what every step requires.
        scene.apply(0, auto_agent("reviewer", roles, &["review"]));
        let reviewer = crate::identity::AgentId {
            principal: scene.fixture.founder.key(),
            name: AgentName::new("reviewer").unwrap(),
        };
        scene
            .state
            .startable(scene.device(0), &reviewer, &BTreeSet::new())
            .iter()
            .map(|(_, role)| role.agent_role())
            .collect()
    };
    for role in [
        AgentRole::Work,
        AgentRole::Review,
        AgentRole::Supervise,
        AgentRole::Diagnose,
    ] {
        assert_eq!(offered(&[role]), [role]);
    }
    assert_eq!(
        offered(&[AgentRole::Work, AgentRole::Review]),
        [AgentRole::Review, AgentRole::Work]
    );
}

#[test]
fn a_blocker_that_mentions_an_agent_goes_to_it_whatever_its_roles() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("asked")).id().into();
    scene.apply(0, blocker(task, "@reviewer is this right?"));
    assert_eq!(scene.ranked(task, &SessionRole::Supervise).len(), 3);
}

#[test]
fn new_work_is_ranked_by_hash_alike_on_every_device() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("new")).id().into();
    let ranked = scene.ranked(task, &SessionRole::Work);
    let mut by_hash: Vec<DeviceKey> = (0..3).map(|index| scene.device(index)).collect();
    by_hash.sort_by_key(|device| std::cmp::Reverse(rendezvous(task, &SessionRole::Work, *device)));
    assert_eq!(ranked, by_hash);
    let placement = scene.placement(1);
    for (rank, device) in ranked.iter().enumerate() {
        assert_eq!(placement.rank(task, &SessionRole::Work, *device), rank);
    }
}

#[test]
fn work_goes_first_to_the_device_of_the_latest_work_session() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("started")).id().into();
    let by_hash = scene.ranked(task, &SessionRole::Work);
    // Each device in turn is where the work last was, whatever the hash says.
    for home in [by_hash[2], by_hash[1], by_hash[0]] {
        let index = (0..3).find(|index| scene.device(*index) == home).unwrap();
        scene.interrupted_on(index, task);
        let ranked = scene.ranked(task, &SessionRole::Work);
        assert_eq!(ranked[0], home);
        let rest: Vec<_> = by_hash
            .iter()
            .copied()
            .filter(|device| *device != home)
            .collect();
        assert_eq!(ranked[1..], rest, "the rest keep the order of the hash");
    }
}

#[test]
fn work_does_not_go_to_the_device_that_lost_the_race_for_it() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("raced")).id().into();
    scene.apply(0, start_session("coder", task));
    let lost: SessionId = scene.apply(1, start_session("coder", task)).id().into();
    scene.apply(1, end_session(lost, EndReason::Outclaimed));
    assert_eq!(
        scene.state.home(task, &SessionRole::Work),
        Some(scene.device(0))
    );
}

#[test]
fn a_review_goes_first_to_the_device_that_submitted_the_work() {
    for submitter in 0..3 {
        let mut scene = Scene::new();
        let task: TaskId = scene
            .apply(0, create_reviewed("reviewed", "light"))
            .id()
            .into();
        // Worked on elsewhere before, which says nothing about the review.
        scene.interrupted_on((submitter + 1) % 3, task);
        let session: SessionId = scene
            .apply(submitter, start_session("coder", task))
            .id()
            .into();
        scene.apply(submitter, moved(task, TaskState::Review));
        scene.apply(submitter, submit_session(session, commit(1)));
        let role = SessionRole::Review {
            commit: Some(commit(1)),
            step: None,
        };
        let ranked = scene.ranked(task, &role);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0], scene.device(submitter));
    }
}

/// Ends `session` as a stop does, and returns its blocker on `item`.
fn stop(scene: &mut Scene, item: TaskId, session: SessionId) -> CommentId {
    let left = scene.apply(0, blocker(item, "@ada stopped it")).id().into();
    scene.apply(
        0,
        EventBody::SessionEnded(SessionEnded {
            session,
            reason: EndReason::Cancelled,
            because: Some(left),
            head: None,
        }),
    );
    left
}

#[test]
fn a_stopped_review_step_starts_nowhere_until_its_blocker_is_resolved() {
    let mut scene = Scene::new();
    let task: TaskId = scene
        .apply(0, create_reviewed("reviewed", "light"))
        .id()
        .into();
    let work: SessionId = scene.apply(0, start_session("coder", task)).id().into();
    scene.apply(0, moved(task, TaskState::Review));
    scene.apply(0, submit_session(work, commit(1)));
    let role = SessionRole::Review {
        commit: Some(commit(1)),
        step: None,
    };
    assert_eq!(scene.ranked(task, &role).len(), 3);
    let review = scene
        .apply(0, start_review("reviewer", task, commit(1)))
        .id()
        .into();

    let left = stop(&mut scene, task, review);
    assert_eq!(scene.ranked(task, &role), []);
    assert_eq!(
        scene.state.ensure_not_stopped(task, &role),
        Err(Blocked::Stopped {
            task,
            role: role.clone(),
            blocker: left
        })
    );
    let other_step = SessionRole::Review {
        commit: Some(commit(1)),
        step: Some(ReviewStepName::new("security").unwrap()),
    };
    assert_eq!(scene.state.ensure_not_stopped(task, &other_step), Ok(()));

    scene.apply(0, resolving(task, "go on", &[left]));
    assert_eq!(scene.ranked(task, &role).len(), 3);
    assert_eq!(scene.state.ensure_not_stopped(task, &role), Ok(()));
}

#[test]
fn stopped_supervision_starts_nowhere_until_its_blocker_is_resolved() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("blocked")).id().into();
    scene.apply(0, blocker(task, "which crate?"));
    let role = SessionRole::Supervise;
    assert_eq!(scene.ranked(task, &role).len(), 3);
    let session = scene
        .apply(0, start_session_as("boss", task, role.clone()))
        .id()
        .into();

    let left = stop(&mut scene, task, session);
    assert_eq!(scene.ranked(task, &role), []);
    scene.apply(0, resolving(task, "answer it", &[left]));
    assert_eq!(
        scene.ranked(task, &role).len(),
        3,
        "the question is still open"
    );
}

#[test]
fn a_stopped_diagnosis_is_held_until_its_blocker_is_resolved() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("failed")).id().into();
    let role = SessionRole::Diagnose;
    let session = scene
        .apply(0, start_session_as("reviewer", task, role.clone()))
        .id()
        .into();
    let left = stop(&mut scene, task, session);
    assert_eq!(scene.state.stop_blocker(task, &role), Some(left));
    assert_eq!(scene.ranked(task, &SessionRole::Work), []);
    scene.apply(0, resolving(task, "try again", &[left]));
    assert_eq!(scene.state.stop_blocker(task, &role), None);
    assert_eq!(scene.ranked(task, &SessionRole::Work).len(), 3);
}

#[test]
fn supervision_goes_first_to_the_device_of_the_session_that_waits() {
    for waiting in 0..3 {
        let mut scene = Scene::new();
        let task: TaskId = scene.apply(0, create("blocked")).id().into();
        let session: SessionId = scene
            .apply(waiting, start_session("coder", task))
            .id()
            .into();
        let actor = scene.fixture.agent_actor("coder", session);
        let asked = scene.fixture.author_as(
            &scene.state,
            waiting,
            actor,
            scene.clock + 1,
            blocker(task, "which crate?"),
        );
        scene
            .state
            .receive(asked, crate::state::Trust::Untrusted)
            .unwrap();
        scene.clock += 1;
        let ranked = scene.ranked(task, &SessionRole::Supervise);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0], scene.device(waiting));
    }
}

#[test]
fn a_diagnosis_has_no_home_and_goes_by_hash() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("fragile")).id().into();
    scene.interrupted_on(1, task);
    assert_eq!(scene.state.home(task, &SessionRole::Diagnose), None);
    assert_eq!(
        scene.state.home(task, &SessionRole::Work),
        Some(scene.device(1))
    );
}

#[test]
fn left_out_are_devices_without_a_free_slot_or_what_is_required_or_a_lease() {
    let mut scene = Scene::new();
    scene.apply(1, profile("linux x86_64, gpu", 2));
    scene.apply(2, profile("linux x86_64, gpu", 1));
    let EventBody::TaskCreated(created) = create("needs a gpu") else {
        unreachable!()
    };
    let needs_gpu: TaskId = scene
        .apply(
            0,
            EventBody::TaskCreated(TaskCreated {
                requires: vec![Requirement::new("gpu").unwrap()],
                ..created
            }),
        )
        .id()
        .into();
    assert_eq!(
        scene.ranked(needs_gpu, &SessionRole::Work).len(),
        2,
        "only devices with a gpu"
    );

    // Device 2 runs one session at most, and now runs one.
    let busy: TaskId = scene.apply(0, create("other")).id().into();
    scene.apply(2, start_session("coder", busy));
    assert_eq!(
        scene.ranked(needs_gpu, &SessionRole::Work),
        [scene.device(1)]
    );

    // Device 1 has not been heard from for longer than the lease: device 0 leaves it out, and
    // device 1 never leaves itself out.
    let lease_ms = u64::try_from(scene.state.lease().as_millis()).unwrap();
    let now_ms = scene.clock + lease_ms + 1;
    let presence = Presence::new(scene.clock, [(scene.device(0), now_ms)]);
    let task: TaskId = scene.apply(0, create("anywhere")).id().into();
    let from_device_0 = scene.state.placement(scene.device(0), &presence, now_ms);
    assert!(
        from_device_0
            .ranked(needs_gpu, &SessionRole::Work)
            .is_empty()
    );
    assert_eq!(
        from_device_0.ranked(task, &SessionRole::Work),
        [scene.device(0)]
    );
    let from_device_1 = scene.state.placement(scene.device(1), &presence, now_ms);
    assert_eq!(
        from_device_1.ranked(needs_gpu, &SessionRole::Work),
        [scene.device(1)]
    );
    assert_eq!(
        from_device_0.rank(needs_gpu, &SessionRole::Work, scene.device(0)),
        0,
        "a device that could not take it comes after all that could"
    );
}

#[test]
fn a_device_takes_its_turn_only_once_it_heard_from_every_device_ranked_ahead() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("new")).id().into();
    let ranked = scene.ranked(task, &SessionRole::Work);
    let placement = scene.placement(0);
    let turn = |heard: &[DeviceKey], device: DeviceKey| {
        let presence = Presence::new(scene.clock, heard.iter().map(|key| (*key, scene.clock)));
        placement.turn(task, &SessionRole::Work, device, &presence)
    };

    // The first has no one ahead to hear from.
    assert_eq!(turn(&[], ranked[0]), Turn::Rank(0));
    // Before it heard from a device ahead, a claim of that device could not have reached it.
    assert_eq!(turn(&[], ranked[2]), Turn::Unheard(ranked[0]));
    assert_eq!(turn(&[ranked[0]], ranked[2]), Turn::Unheard(ranked[1]));
    assert_eq!(turn(&[ranked[0], ranked[1]], ranked[2]), Turn::Rank(2));
    // Who comes after it does not matter.
    assert_eq!(turn(&[ranked[0]], ranked[1]), Turn::Rank(1));
}

#[test]
fn one_device_is_always_first() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(
        &mut state,
        0,
        2_000,
        auto_agent("coder", &[AgentRole::Work], &[]),
    );
    fixture.apply(&mut state, 0, 2_001, profile("linux", 1));
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_002, create("alone"))
        .id()
        .into();
    let device = fixture.devices[0].key();
    let placement = state.placement(device, &Presence::new(2_002, []), 2_002);
    assert_eq!(placement.rank(task, &SessionRole::Work, device), 0);
    assert_eq!(Placement::delay(0), std::time::Duration::ZERO);
    assert_eq!(Placement::delay(2), RANK_DELAY * 2);
}

#[test]
fn the_hash_spreads_things_evenly_and_a_device_that_leaves_takes_only_its_own() {
    let fixture = Fixture::new(4);
    let devices: Vec<DeviceKey> = fixture.devices.iter().map(|device| device.key()).collect();
    let items: Vec<TaskId> = (0u32..4_000)
        .map(|index| EventId::of(&index.to_le_bytes()).into())
        .collect();
    let first = |item: TaskId, devices: &[DeviceKey]| {
        *devices
            .iter()
            .max_by_key(|device| rendezvous(item, &SessionRole::Work, **device))
            .unwrap()
    };
    let mut taken: BTreeMap<DeviceKey, usize> = BTreeMap::new();
    for item in &items {
        *taken.entry(first(*item, &devices)).or_default() += 1;
    }
    // 1 000 each is expected; the standard deviation is about 27.
    for (device, count) in &taken {
        assert!((880..=1_120).contains(count), "{device:?} takes {count}");
    }
    assert_eq!(taken.len(), 4);

    let without_last = &devices[..3];
    for item in &items {
        let before = first(*item, &devices);
        if before != devices[3] {
            assert_eq!(first(*item, without_last), before);
        }
    }

    // A review step is a thing of its own.
    let review = SessionRole::Review {
        commit: Some(commit(1)),
        step: None,
    };
    let differs = items
        .iter()
        .filter(|item| {
            rendezvous(**item, &review, devices[0])
                != rendezvous(**item, &SessionRole::Work, devices[0])
        })
        .count();
    assert_eq!(differs, items.len());
}

#[test]
fn a_workforce_hold_starts_nothing_in_any_role_and_a_device_hold_nothing_on_that_device() {
    let mut scene = Scene::new();
    let task: TaskId = scene.apply(0, create("new")).id().into();
    let reviewed: TaskId = scene
        .apply(0, create_reviewed("reviewed", "light"))
        .id()
        .into();
    let session: SessionId = scene.apply(0, start_session("coder", reviewed)).id().into();
    scene.apply(0, moved(reviewed, TaskState::Review));
    scene.apply(0, submit_session(session, commit(1)));
    let review = SessionRole::Review {
        commit: Some(commit(1)),
        step: None,
    };
    let everywhere: Vec<DeviceKey> = (0..3).map(|index| scene.device(index)).collect();
    let devices = |scene: &Scene, item, role: &SessionRole| {
        let mut ranked = scene.ranked(item, role);
        ranked.sort();
        ranked
    };
    let mut all = everywhere.clone();
    all.sort();
    assert_eq!(devices(&scene, task, &SessionRole::Work), all);
    assert_eq!(devices(&scene, reviewed, &review), all);

    let held = scene.apply(2, place_hold(crate::hold::HoldScope::Workforce));
    for index in 0..3 {
        assert!(
            scene
                .placement(index)
                .ranked(task, &SessionRole::Work)
                .is_empty()
        );
        assert!(scene.placement(index).ranked(reviewed, &review).is_empty());
    }
    scene.apply(0, lift_hold(&held));

    let on_device = scene.apply(
        0,
        place_hold(crate::hold::HoldScope::Device(scene.device(1))),
    );
    let others: Vec<DeviceKey> = all
        .iter()
        .copied()
        .filter(|device| *device != scene.device(1))
        .collect();
    assert_eq!(devices(&scene, task, &SessionRole::Work), others);
    assert_eq!(devices(&scene, reviewed, &review), others);
    scene.apply(1, lift_hold(&on_device));
    assert_eq!(devices(&scene, task, &SessionRole::Work), all);
}

#[test]
fn a_removed_device_is_placed_nothing_and_no_other_waits_for_it() {
    let mut scene = Scene::new();
    let item: TaskId = scene.apply(0, create("work")).id().into();
    scene.interrupted_on(1, item);
    assert_eq!(scene.ranked(item, &SessionRole::Work)[0], scene.device(1));
    let removal = scene.fixture.remove_device(0, scene.device(1));
    scene.apply(0, removal);

    let ranked = scene.placement(0).ranked(item, &SessionRole::Work).to_vec();
    assert_eq!(ranked.len(), 2);
    assert!(!ranked.contains(&scene.device(1)));
    // Nor does the removed device offer itself anything, once it knows.
    let there = scene.placement(1);
    assert!(
        !there
            .ranked(item, &SessionRole::Work)
            .contains(&scene.device(1))
    );
    assert!(scene.state.auto_agents(scene.device(1)).is_empty());
}
