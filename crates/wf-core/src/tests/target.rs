use crate::claims::{Listener, Presence};
use crate::event::{BundleChange, Change, Event, EventBody};
use crate::id::{BundleId, EventId, HashId, TaskId};
use crate::identity::Actor;
use crate::item::{TaskEntry, TaskState};
use crate::review::{PendingMerge, ReviewStatus};
use crate::session::CommitId;
use crate::state::{State, Trust};
use crate::target::{MoveCause, TargetUse};
use crate::testing::*;
use crate::validate::PolicyViolation;

fn commit(byte: u8) -> CommitId {
    let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
    CommitId::Git(text.parse().unwrap())
}

/// Two devices of `@ada` and a task submitted at `commit(1)`, which needs no review: it waits in
/// `review` for its merge.
fn submitted() -> (Fixture, State, TaskId) {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_001, create("work"))
        .id()
        .into();
    let session = fixture
        .apply(&mut state, 0, 2_002, start_session("coder", task))
        .id()
        .into();
    fixture.apply(&mut state, 0, 2_003, moved(task, TaskState::Review));
    fixture.apply(&mut state, 0, 2_004, submit_session(session, commit(1)));
    (fixture, state, task)
}

fn daemon(fixture: &Fixture) -> Actor {
    Actor::Daemon(fixture.founder.key())
}

/// Writes `body` as the daemon of `device` on `state`.
fn write(
    fixture: &Fixture,
    state: &mut State,
    device: usize,
    now_ms: u64,
    body: EventBody,
) -> Event {
    let event = fixture.author_as(state, device, daemon(fixture), now_ms, body);
    state.receive(event.clone(), Trust::Untrusted).unwrap();
    event
}

fn received(state: &State, events: &[&Event]) -> State {
    let mut state = state.clone();
    for event in events {
        state.receive((*event).clone(), Trust::Untrusted).unwrap();
    }
    state
}

fn merge_of(state: &State, item: TaskId) -> Option<ReviewStatus> {
    state.review_status(item)
}

#[test]
fn the_target_is_the_end_of_the_chain_of_moves() {
    let (fixture, mut state, task) = submitted();
    assert_eq!(
        state.target_commit(&main_branch()),
        None,
        "no move named a tip yet"
    );
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    assert_eq!(state.target_commit(&main_branch()), Some(commit(11)));
    write(
        &fixture,
        &mut state,
        0,
        3_001,
        merged_onto(task, commit(1), commit(12), commit(11)),
    );
    assert_eq!(state.target_commit(&main_branch()), Some(commit(12)));
    assert_eq!(
        state.target_tip(&main_branch()).unwrap().cause,
        MoveCause::Merge { task }
    );
    // A merge that found the work landed already moved nothing.
    write(
        &fixture,
        &mut state,
        0,
        3_002,
        merged(task, commit(1), commit(12)),
    );
    assert_eq!(state.target_commit(&main_branch()), Some(commit(12)));
    assert_eq!(state.lost_moves(fixture.devices[0].key()).count(), 0);
}

#[test]
fn of_two_moves_onto_the_same_tip_the_earliest_wins_on_every_device() {
    let (fixture, mut state, task) = submitted();
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    // Cut off from each other: device 1 merges the task, and the principal pushes to device 0
    // later.
    let mut merging = state.clone();
    let merge = write(
        &fixture,
        &mut merging,
        1,
        4_000,
        merged_onto(task, commit(1), commit(12), commit(11)),
    );
    let mut pushing = state.clone();
    let push = write(
        &fixture,
        &mut pushing,
        0,
        5_000,
        target_moved(commit(13), commit(11)),
    );
    // A push on top of the lost one loses with it.
    let after = write(
        &fixture,
        &mut pushing,
        0,
        5_001,
        target_moved(commit(14), commit(13)),
    );

    let one = received(&state, &[&merge, &push, &after]);
    let other = received(&state, &[&push, &after, &merge]);
    assert_eq!(one, other);
    assert_eq!(one.target_commit(&main_branch()), Some(commit(12)));
    let lost: Vec<EventId> = one
        .lost_moves(fixture.devices[0].key())
        .map(|step| step.event())
        .collect();
    assert_eq!(lost, sorted([push.id(), after.id()]));
    assert_eq!(one.lost_moves(fixture.devices[1].key()).count(), 0);
    assert!(matches!(
        merge_of(&one, task),
        Some(ReviewStatus::Merged { commit: merge }) if merge == commit(12)
    ));
    // The principal hears of the latest push that lost, until a later one is on the chain.
    let principal = fixture.founder.key();
    let pushes: Vec<EventId> = one
        .lost_pushes(principal)
        .iter()
        .map(|push| push.event())
        .collect();
    assert_eq!(pushes, [after.id()]);
    let mut rebased = one.clone();
    write(
        &fixture,
        &mut rebased,
        0,
        6_000,
        target_moved(commit(15), commit(12)),
    );
    assert_eq!(rebased.lost_pushes(principal), []);
}

/// A push on top of another that lost took both off the chain, so both are to be rebased.
#[test]
fn a_lost_push_goes_on_from_the_chain_below_every_lost_move() {
    let (fixture, mut state, _) = submitted();
    let principal = fixture.founder.key();
    for (at, commit_to, onto) in [(4_000, 12, 11), (4_001, 13, 11), (4_002, 14, 13)] {
        let body = target_moved(commit(commit_to), commit(onto));
        write(&fixture, &mut state, 0, at, body);
    }
    let lost = state.lost_pushes(principal);
    assert_eq!(lost.len(), 1);
    assert_eq!(lost[0].commit, commit(14));
    assert_eq!(state.lost_from(&lost[0]), commit(11));
}

/// Moves of two branches from the same tip, by two devices at once, are no fork: each branch has a
/// chain of its own.
#[test]
fn each_target_branch_has_its_own_chain_and_its_own_forks() {
    let (fixture, mut state, task) = submitted();
    let (main, release) = (main_branch(), branch("release"));
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let released = write(
        &fixture,
        &mut state.clone(),
        0,
        4_000,
        into_target(target_moved(commit(12), commit(11)), "release"),
    );
    let mut merging = state.clone();
    let merge = write(
        &fixture,
        &mut merging,
        1,
        4_001,
        merged_onto(task, commit(1), commit(13), commit(11)),
    );
    let one = received(&state, &[&released, &merge]);
    assert_eq!(one, received(&state, &[&merge, &released]));
    assert_eq!(one.target_commit(&main), Some(commit(13)));
    assert_eq!(one.target_commit(&release), Some(commit(12)));
    assert_eq!(one.target_commit(&branch("other")), None);
    assert_eq!(
        one.chain_commits(&release),
        [commit(11), commit(12)].into(),
        "without the commits only `main` was at"
    );
    assert!(!one.move_lost(released.id()) && !one.move_lost(merge.id()));
    let live = one.live_tasks().find(|live| live.id() == task).unwrap();
    assert_eq!(live.latest_merge().unwrap().target, main);

    // The merge lost a fork of `main` to a push before it: the push to `release` stays. A later
    // push that lost on `release` waits beside the one that lost on `main`.
    let first = fixture.author_as(
        &state,
        0,
        daemon(&fixture),
        3_500,
        target_moved(commit(14), commit(11)),
    );
    let mut both = received(&one, &[&first]);
    fixture.apply(&mut both, 1, 5_000, moved(task, TaskState::Done));
    let there = everyone_there(&fixture);
    let device = fixture.devices[1].key();
    assert_eq!(both.target_commit(&main), Some(commit(14)));
    assert_eq!(both.target_commit(&release), Some(commit(12)));
    assert_eq!(both.lost_merges(device, &there, NOW_MS), vec![task]);
    for (now_ms, target) in [(6_000, "main"), (6_001, "release")] {
        write(
            &fixture,
            &mut both,
            0,
            now_ms,
            into_target(target_moved(commit(15), commit(11)), target),
        );
    }
    let lost_on = |state: &State| -> Vec<String> {
        state
            .lost_pushes(fixture.founder.key())
            .iter()
            .map(|push| push.target.to_string())
            .collect()
    };
    assert_eq!(lost_on(&both), ["main", "release"]);
    // A push that lands on `release` settles only the one that lost there.
    write(
        &fixture,
        &mut both,
        0,
        6_002,
        into_target(target_moved(commit(16), commit(12)), "release"),
    );
    assert_eq!(lost_on(&both), ["main"]);
}

#[test]
fn a_task_goes_into_its_own_target_else_its_bundles_else_the_policys() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle = into_target(create_bundle("Release", BundleState::Open), "release");
    let bundle = fixture.apply(&mut state, 0, 2_000, bundle).id().into();
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_001, create("work"))
        .id()
        .into();
    let target = |state: &State| {
        let live = state.live_tasks().find(|live| live.id() == task).unwrap();
        state.target_of(live).unwrap().to_string()
    };
    assert_eq!(target(&state), "main");
    fixture.apply(&mut state, 0, 2_002, put_in_bundle(task, Some(bundle)));
    assert_eq!(target(&state), "release");
    fixture.apply(
        &mut state,
        0,
        2_003,
        edit(task, Change::Target(Some(branch("hotfix")))),
    );
    assert_eq!(target(&state), "hotfix");
    fixture.apply(&mut state, 0, 2_004, edit(task, Change::Target(None)));
    fixture.apply(
        &mut state,
        0,
        2_005,
        edit_bundle(bundle, BundleChange::Target(None)),
    );
    assert_eq!(target(&state), "main");
}

/// Writes `body` after the checks its author makes.
#[test]
fn an_event_that_gives_work_to_another_target_than_the_policys_names_it() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle: BundleId = fixture
        .apply(
            &mut state,
            0,
            2_000,
            into_target(
                create_bundle("Release", crate::item::BundleState::Open),
                "release",
            ),
        )
        .id()
        .into();
    let plain: TaskId = fixture
        .apply(&mut state, 0, 2_001, create("plain"))
        .id()
        .into();
    let own: TaskId = fixture
        .apply(&mut state, 0, 2_002, into_target(create("own"), "next"))
        .id()
        .into();
    let given = |body: EventBody| state.target_given_by(&body).map(|name| name.to_string());
    let named = |name: &str| Some(name.to_string());
    assert_eq!(given(create("x")), None);
    assert_eq!(given(into_target(create("x"), "main")), None);
    assert_eq!(given(into_target(create("x"), "next")), named("next"));
    assert_eq!(
        given(edit(plain, Change::Bundle(Some(bundle)))),
        named("release")
    );
    assert_eq!(
        given(edit(plain, Change::Target(Some(branch("next"))))),
        named("next")
    );
    assert_eq!(given(edit(own, Change::Target(None))), None);
    assert_eq!(
        given(edit(own, Change::Bundle(Some(bundle)))),
        None,
        "its own target stays"
    );
    assert_eq!(given(edit(own, Change::Title("y".into()))), None);
    assert_eq!(given(moved(own, TaskState::Open)), named("next"));
    assert_eq!(given(moved(own, TaskState::Cancelled)), None);
    assert_eq!(given(moved(plain, TaskState::Open)), None);
    assert_eq!(
        given(EventBody::BundleEdited(crate::event::BundleEdited {
            bundle,
            changes: vec![BundleChange::Target(Some(branch("next")))],
        })),
        named("next")
    );
}

fn checked(
    fixture: &Fixture,
    state: &mut State,
    now_ms: u64,
    body: EventBody,
) -> Result<EventId, PolicyViolation> {
    state.check_policy(&body)?;
    Ok(fixture.apply(state, 0, now_ms, body).id())
}

/// `dependent` and `dependency` with their targets, when `result` refuses the dependency for them.
fn across(result: Result<EventId, PolicyViolation>) -> (TaskId, String, TaskId, String) {
    let error = result.unwrap_err();
    let PolicyViolation::DependencyAcrossTargets(across) = error else {
        panic!("{error}");
    };
    (
        across.dependent,
        across.dependent_target.to_string(),
        across.dependency,
        across.dependency_target.to_string(),
    )
}

#[test]
fn a_dependency_between_two_targets_is_refused_from_both_sides() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut now_ms = 2_000;
    let mut write = |state: &mut State, body| {
        now_ms += 1;
        checked(&fixture, state, now_ms, body)
    };
    let (main, release) = ("main".to_string(), "release".to_string());
    let into_release = |task| edit(task, Change::Target(Some(branch("release"))));
    let first: TaskId = write(&mut state, create("first")).unwrap().into();
    let second: TaskId = write(&mut state, create("second")).unwrap().into();
    let released: TaskId = write(&mut state, into_target(create("fix"), "release"))
        .unwrap()
        .into();

    // As the link is written, on its own or with the task.
    let error = state
        .check_policy(&depends_on(released, first))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "#{}, whose target is `release`, cannot depend on #{}, whose target is `main`: it \
             would start without that work, which does not go into `release`",
            released.short(),
            first.short()
        )
    );
    let new = create_placed("later", None, &[released]);
    assert!(matches!(
        write(&mut state, new),
        Err(PolicyViolation::NewDependencyAcrossTargets { dependency, .. })
            if dependency == released
    ));
    let new = into_target(create_placed("later", None, &[released]), "release");
    write(&mut state, new).unwrap();
    write(&mut state, depends_on(second, first)).unwrap();

    // As the target of either end changes, or a bundle changes it.
    assert_eq!(
        across(write(&mut state, into_release(second))),
        (second, release.clone(), first, main.clone())
    );
    assert_eq!(
        across(write(&mut state, into_release(first))),
        (second, main.clone(), first, release.clone())
    );
    let bundle = into_target(create_bundle("Release", BundleState::Open), "release");
    let bundle: BundleId = write(&mut state, bundle).unwrap().into();
    assert_eq!(
        across(write(&mut state, put_in_bundle(first, Some(bundle)))),
        (second, main.clone(), first, release.clone())
    );
    // One edit counts as a whole, and naming the target a task has already changes nothing.
    let joins_and_stays = EventBody::TaskEdited(crate::event::TaskEdited {
        task: first,
        changes: vec![
            Change::Bundle(Some(bundle)),
            Change::Target(Some(main_branch())),
        ],
    });
    write(&mut state, joins_and_stays).unwrap();

    // The tasks of a bundle change their target together.
    let plan: BundleId = write(&mut state, create_bundle("Plan", BundleState::Open))
        .unwrap()
        .into();
    write(&mut state, put_in_bundle(second, Some(plan))).unwrap();
    let retarget = |bundle| edit_bundle(bundle, BundleChange::Target(Some(branch("release"))));
    assert_eq!(
        across(write(&mut state, retarget(plan))),
        (second, release, first, main)
    );
    let leaves = EventBody::TaskEdited(crate::event::TaskEdited {
        task: first,
        changes: vec![Change::Bundle(Some(plan)), Change::Target(None)],
    });
    write(&mut state, leaves).unwrap();
    write(&mut state, retarget(plan)).unwrap();
    let targets: Vec<String> = state
        .bundle_members(plan)
        .map(|task| state.target_of(task).unwrap().to_string())
        .collect();
    assert_eq!(targets, ["release", "release"]);
}

#[test]
fn the_target_of_a_task_that_work_has_begun_on_does_not_change() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let plan: BundleId = fixture
        .apply(
            &mut state,
            0,
            2_001,
            create_bundle("Plan", BundleState::Open),
        )
        .id()
        .into();
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_002, create_placed("work", Some(plan), &[]))
        .id()
        .into();
    let into_release = [
        edit(task, Change::Target(Some(branch("release")))),
        edit_bundle(plan, BundleChange::Target(Some(branch("release")))),
    ];
    let refused = |state: &State| {
        into_release
            .iter()
            .map(|body| match state.check_policy(body) {
                Ok(()) => false,
                Err(PolicyViolation::TargetOfBegunWork { task: begun, .. }) => begun == task,
                Err(other) => panic!("{other}"),
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(refused(&state), [false, false]);

    // A session that ends without commits leaves nothing behind; while it runs, it may commit.
    let session = fixture
        .apply(&mut state, 0, 3_000, start_session("coder", task))
        .id()
        .into();
    assert_eq!(refused(&state), [true, true]);
    fixture.apply(
        &mut state,
        0,
        3_001,
        end_session(session, crate::session::EndReason::Released),
    );
    assert_eq!(refused(&state), [false, false]);

    let session = fixture
        .apply(&mut state, 0, 4_000, start_session("coder", task))
        .id()
        .into();
    fixture.apply(
        &mut state,
        0,
        4_001,
        end_session_at(session, crate::session::EndReason::Released, commit(1)),
    );
    assert_eq!(refused(&state), [true, true]);
    // Leaving the bundle keeps the target, so that is fine, and so is what does not concern it.
    for body in [
        put_in_bundle(task, None),
        edit(task, Change::Target(Some(main_branch()))),
        edit(task, Change::Title("still work".into())),
    ] {
        state.check_policy(&body).unwrap();
    }
}

#[test]
fn a_device_fetches_the_tip_of_every_target_also_of_one_left() {
    let (fixture, mut state, _) = submitted();
    let released = fixture
        .apply(&mut state, 0, 3_000, into_target(create("fix"), "release"))
        .id()
        .into();
    for (now_ms, target, tip) in [(3_001, "main", 11), (3_002, "release", 12)] {
        write(
            &fixture,
            &mut state,
            0,
            now_ms,
            into_target(target_moved(commit(tip), commit(10)), target),
        );
    }
    let tips = |state: &State| -> Vec<CommitId> {
        state
            .named_commits()
            .iter()
            .filter(|named| named.naming == crate::commits::Naming::Target)
            .map(|named| named.commit)
            .collect()
    };
    assert_eq!(tips(&state), [commit(11), commit(12)]);
    fixture.apply(&mut state, 0, 3_003, moved(released, TaskState::Done));
    let release = branch("release");
    assert_eq!(state.targets()[&release], TargetUse::Left);
    assert_eq!(
        tips(&state),
        [commit(11), commit(12)],
        "its last merge may still be on its way"
    );
}

/// In merge mode `origin` the daemon of every device that fetches the origin writes the move it
/// sees, so two devices write the same move onto the same tip at once. The later one is off the
/// chain, and still neither a lost push nor in the way of what goes on from it.
#[test]
fn the_same_move_written_by_two_devices_at_once_loses_nothing() {
    let (fixture, mut state, task) = submitted();
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let (mut first, mut second) = (state.clone(), state.clone());
    let early = write(
        &fixture,
        &mut first,
        0,
        4_000,
        target_moved(commit(12), commit(11)),
    );
    let late = write(
        &fixture,
        &mut second,
        1,
        4_001,
        target_moved(commit(12), commit(11)),
    );
    // Device 1 merges the task onto the move as it wrote it, before it hears of the other.
    let merge = write(
        &fixture,
        &mut second,
        1,
        5_000,
        merged_onto(task, commit(1), commit(13), commit(12)),
    );
    // A push of the principal from the tip the origin moved from is still a push that lost.
    let push = write(
        &fixture,
        &mut first,
        0,
        4_500,
        target_moved(commit(14), commit(11)),
    );

    let one = received(&state, &[&early, &late, &merge, &push]);
    let other = received(&state, &[&merge, &push, &late, &early]);
    assert_eq!(one, other);
    assert_eq!(one.target_commit(&main_branch()), Some(commit(13)));
    assert!(!one.move_lost(late.id()) && !one.move_lost(early.id()));
    assert_eq!(one.lost_moves(fixture.devices[1].key()).count(), 0);
    assert!(matches!(
        merge_of(&one, task),
        Some(ReviewStatus::Merged { commit: merged }) if merged == commit(13)
    ));
    let there = everyone_there(&fixture);
    for device in [0, 1] {
        let device = fixture.devices[device].key();
        assert!(one.lost_merges(device, &there, NOW_MS).is_empty());
    }
    let pushes: Vec<EventId> = one
        .lost_pushes(fixture.founder.key())
        .iter()
        .map(|push| push.event())
        .collect();
    assert_eq!(pushes, [push.id()], "the push, and not the second move");
}

/// A branch pushed on two devices before either heard of the other begins on both. The earliest
/// says where, and the other beginning is no push that lost.
#[test]
fn a_target_that_two_devices_begin_at_once_loses_nothing() {
    let (fixture, state, _) = submitted();
    let begins = |at| into_target(target_moved(at, at), "release");
    let (mut first, mut second) = (state.clone(), state.clone());
    let early = write(&fixture, &mut first, 0, 4_000, begins(commit(11)));
    let late = write(&fixture, &mut second, 1, 4_001, begins(commit(12)));
    let both = received(&state, &[&late, &early]);
    assert_eq!(both, received(&state, &[&early, &late]));
    assert_eq!(both.target_commit(&branch("release")), Some(commit(11)));
    assert_eq!(both.lost_pushes(fixture.founder.key()), []);

    // What the second device has on top is a push from there.
    let mut after = both.clone();
    let push = into_target(target_moved(commit(12), commit(11)), "release");
    write(&fixture, &mut after, 1, 5_000, push);
    assert_eq!(after.target_commit(&branch("release")), Some(commit(12)));
    assert_eq!(after.lost_pushes(fixture.founder.key()), []);
}

fn sorted(mut ids: [EventId; 2]) -> Vec<EventId> {
    ids.sort();
    ids.to_vec()
}

#[test]
fn a_merge_that_lost_a_fork_waits_for_its_merge_again() {
    let (fixture, mut state, task) = submitted();
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let mut pushing = state.clone();
    let push = write(
        &fixture,
        &mut pushing,
        0,
        4_000,
        target_moved(commit(13), commit(11)),
    );
    // Device 1 merges the task later, onto the same tip, and moves it to done.
    write(
        &fixture,
        &mut state,
        1,
        5_000,
        merged_onto(task, commit(1), commit(12), commit(11)),
    );
    fixture.apply(&mut state, 1, 5_001, moved(task, TaskState::Done));
    let device = fixture.devices[1].key();
    let there = everyone_there(&fixture);
    let lost_merges = |state: &State, device| state.lost_merges(device, &there, NOW_MS);
    assert!(lost_merges(&state, device).is_empty());

    state.receive(push, Trust::Untrusted).unwrap();
    assert_eq!(state.target_commit(&main_branch()), Some(commit(13)));
    assert_eq!(lost_merges(&state, device), vec![task]);
    assert!(lost_merges(&state, fixture.devices[0].key()).is_empty());
    let Some(TaskEntry::Live(live)) = state.task(task) else {
        panic!("the task is live")
    };
    assert_eq!(
        live.merges().count(),
        0,
        "the lost merge is not in the target"
    );
    assert!(live.all_merges().all(|merge| merge.lost()));
    assert_eq!(
        merge_of(&state, task),
        Some(ReviewStatus::NotNeeded {
            commit: Some(commit(1))
        }),
        "needs no review, and is not merged"
    );

    // Its daemon moves it back to review, and it waits for its merge again.
    fixture.apply(&mut state, 1, 6_000, moved(task, TaskState::Review));
    assert!(lost_merges(&state, device).is_empty());
    assert_eq!(
        state.pending_merges(),
        vec![PendingMerge {
            item: task,
            commit: commit(1)
        }]
    );
    // Merged again on the winner, it stands.
    write(
        &fixture,
        &mut state,
        1,
        6_001,
        merged_onto(task, commit(1), commit(14), commit(13)),
    );
    assert_eq!(state.target_commit(&main_branch()), Some(commit(14)));
    assert!(matches!(
        merge_of(&state, task),
        Some(ReviewStatus::Merged { .. })
    ));
}

const NOW_MS: u64 = 10_000_000;

fn everyone_there(fixture: &Fixture) -> Presence {
    Presence::new(
        0,
        fixture.devices.iter().map(|device| (device.key(), NOW_MS)),
    )
}

#[test]
fn a_device_of_the_principal_sends_back_a_lost_merge_once_its_maker_is_gone() {
    let (fixture, mut state, task) = submitted();
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let push = fixture.author_as(
        &state,
        0,
        daemon(&fixture),
        4_000,
        target_moved(commit(13), commit(11)),
    );
    write(
        &fixture,
        &mut state,
        1,
        5_000,
        merged_onto(task, commit(1), commit(12), commit(11)),
    );
    fixture.apply(&mut state, 1, 5_001, moved(task, TaskState::Done));
    state.receive(push, Trust::Untrusted).unwrap();
    let [other, maker] = [0, 1].map(|index| fixture.devices[index].key());

    // While the maker is there, it alone sends the item back.
    let there = everyone_there(&fixture);
    assert_eq!(state.lost_merges(maker, &there, NOW_MS), vec![task]);
    assert!(state.lost_merges(other, &there, NOW_MS).is_empty());
    // Once it is gone, which may be for good, the other device of the principal does.
    let lease_ms = u64::try_from(state.lease().as_millis()).unwrap();
    let maker_gone = Presence::new(0, [(other, NOW_MS), (maker, NOW_MS - lease_ms - 1)]);
    assert_eq!(state.lost_merges(other, &maker_gone, NOW_MS), vec![task]);
}

#[test]
fn the_chain_starts_at_the_earliest_move() {
    let (fixture, state, _) = submitted();
    // Two devices whose targets were apart before the log named a tip.
    let mut first = state.clone();
    let early = write(
        &fixture,
        &mut first,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let mut second = state.clone();
    let late = write(
        &fixture,
        &mut second,
        1,
        3_500,
        target_moved(commit(21), commit(20)),
    );
    let both = received(&state, &[&late, &early]);
    assert_eq!(both.target_commit(&main_branch()), Some(commit(11)));
    assert_eq!(
        both.lost_moves(fixture.devices[1].key())
            .map(|step| step.event())
            .collect::<Vec<_>>(),
        vec![late.id()]
    );
}

#[test]
fn moves_that_go_round_in_a_circle_are_followed_round_it() {
    let (fixture, mut state, _) = submitted();
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    write(
        &fixture,
        &mut state,
        0,
        3_001,
        target_moved(commit(12), commit(11)),
    );
    write(
        &fixture,
        &mut state,
        0,
        3_002,
        target_moved(commit(11), commit(12)),
    );
    assert_eq!(state.target_commit(&main_branch()), Some(commit(11)));
    assert_eq!(state.lost_moves(fixture.devices[0].key()).count(), 0);
}

#[test]
fn a_circle_before_the_log_named_a_tip_leaves_the_target_where_it_went() {
    let (fixture, state, _) = submitted();
    // The target is at 11: the principal deletes it, pushes 10 and then 11 again, and then a
    // commit on top of it.
    let mut pushing = state.clone();
    let moves = [
        (3_000, commit(10), commit(11)),
        (3_001, commit(11), commit(10)),
        (3_002, commit(12), commit(11)),
    ]
    .map(|(now_ms, moved_to, onto)| {
        write(
            &fixture,
            &mut pushing,
            0,
            now_ms,
            target_moved(moved_to, onto),
        )
    });
    assert_eq!(pushing.target_commit(&main_branch()), Some(commit(12)));
    assert_eq!(pushing.lost_moves(fixture.devices[0].key()).count(), 0);
    let [first, second, third] = &moves;
    assert_eq!(received(&state, &[third, second, first]), pushing);
}

#[test]
fn the_tip_of_the_target_is_among_the_commits_a_device_fetches() {
    let (fixture, mut state, _) = submitted();
    write(
        &fixture,
        &mut state,
        1,
        3_000,
        target_moved(commit(11), commit(10)),
    );
    let named = state.named_commits();
    let target = named
        .iter()
        .find(|named| named.naming == crate::commits::Naming::Target)
        .unwrap();
    assert_eq!(
        (target.commit, target.author),
        (commit(11), fixture.devices[1].key())
    );
}

#[test]
fn the_earliest_claim_of_a_device_that_is_there_holds_the_merge() {
    let (fixture, mut state, task) = submitted();
    let [first, second] = [0, 1].map(|index| fixture.devices[index].key());
    let lease = state.lease();
    let now_ms = 10_000_000;
    let lease_ms = u64::try_from(lease.as_millis()).unwrap();
    let everyone_there = Presence::new(0, [(first, now_ms), (second, now_ms)]);
    assert!(
        state
            .merge_holder(task, commit(1), second, &everyone_there, now_ms)
            .is_none()
    );

    let mut racing = state.clone();
    let late = write(
        &fixture,
        &mut racing,
        1,
        4_000,
        merge_claimed(task, commit(1)),
    );
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        merge_claimed(task, commit(1)),
    );
    state.receive(late, Trust::Untrusted).unwrap();
    for asking in [first, second] {
        let holder = state
            .merge_holder(task, commit(1), asking, &everyone_there, now_ms)
            .unwrap();
        assert_eq!(holder.device, first);
    }
    // A claim on another commit holds nothing of this one.
    assert!(
        state
            .merge_holder(task, commit(2), second, &everyone_there, now_ms)
            .is_none()
    );

    // The first device is gone: the second holds it, as the first still does on its own.
    let first_gone = Presence::new(0, [(first, now_ms - lease_ms - 1), (second, now_ms)]);
    let holder = |asking| {
        state
            .merge_holder(task, commit(1), asking, &first_gone, now_ms)
            .unwrap()
            .device
    };
    assert_eq!(holder(second), second);
    assert_eq!(holder(first), first);
}

#[test]
fn a_sleep_does_not_pass_the_merge_claim_of_another_device_on_before_a_lease() {
    let (fixture, mut state, task) = submitted();
    let [claimant, sleeper] = [0, 1].map(|index| fixture.devices[index].key());
    write(
        &fixture,
        &mut state,
        0,
        3_000,
        merge_claimed(task, commit(1)),
    );
    let lease_ms = u64::try_from(state.lease().as_millis()).unwrap();
    let slept = 10_000_000;
    let mut listener = Listener::new(slept - 1_000);
    listener.hear(claimant, slept);
    let woke = slept + 60 * 60 * 1_000;
    let mut holder = |now_ms| {
        state
            .merge_holder(task, commit(1), sleeper, &listener.presence(now_ms), now_ms)
            .map(|claim| claim.device)
    };
    for now_ms in (woke..=woke + lease_ms).step_by(10_000) {
        assert_eq!(holder(now_ms), Some(claimant));
    }
    assert_eq!(holder(woke + lease_ms + 1), None);
}

#[test]
fn an_agent_writes_no_move_and_no_claim() {
    let (fixture, mut state, task) = submitted();
    let session = fixture
        .apply(&mut state, 0, 3_000, start_session("coder", task))
        .id()
        .into();
    let agent = fixture.agent_actor("coder", session);
    for body in [
        target_moved(commit(11), commit(10)),
        merge_claimed(task, commit(1)),
    ] {
        assert!(matches!(
            state.check_actor(fixture.devices[0].key(), &agent, &body),
            Err(PolicyViolation::AgentCannotWrite(_))
        ));
    }
}
