use crate::event::{BundleChange, Event};
use crate::id::{BundleId, HashId, TaskId};
use crate::identity::Actor;
use crate::item::Priority;
use crate::state::{State, Trust};
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

fn bundle_id(event: &Event) -> BundleId {
    event.id().into()
}

fn task_id(event: &Event) -> TaskId {
    event.id().into()
}

fn members(state: &State, bundle: BundleId) -> Vec<TaskId> {
    state.bundle_members(bundle).map(|task| task.id()).collect()
}

#[test]
fn a_bundle_is_created_edited_and_moved_and_is_an_item() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_000,
        create_bundle("Several principals", BundleState::Draft),
    ));
    fixture.apply(
        &mut state,
        0,
        2_001,
        edit_bundle(bundle, BundleChange::Priority(Some(Priority::P1))),
    );
    fixture.apply(
        &mut state,
        0,
        2_002,
        edit_bundle(bundle, BundleChange::Title("Many principals".into())),
    );
    fixture.apply(
        &mut state,
        0,
        2_003,
        bundle_moved(bundle, BundleState::Open),
    );

    let folded = state.bundle(bundle).unwrap();
    assert_eq!(folded.title(), "Many principals");
    assert_eq!(folded.priority(), Some(Priority::P1));
    assert_eq!(folded.state(), BundleState::Open);
    assert_eq!(state.bundle_id(bundle.into()), Some(bundle));
    assert_eq!(state.task_id(bundle.into()), None);
    assert_eq!(
        state.item(bundle.into()).unwrap().title(),
        "Many principals"
    );
    assert!(state.task(TaskId::from_bytes(*bundle.as_bytes())).is_none());
}

#[test]
fn only_a_principal_moves_a_bundle() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_000,
        create_bundle("plan", BundleState::Draft),
    ));
    let by_daemon = fixture.author_as(
        &state,
        0,
        Actor::Daemon(fixture.founder.key()),
        2_001,
        bundle_moved(bundle, BundleState::Open),
    );
    assert_eq!(
        state.receive(by_daemon, Trust::Untrusted).map(|_| ()),
        Err(Invalid::BundleMovedNotByPrincipal)
    );
    assert_eq!(state.bundle(bundle).unwrap().state(), BundleState::Draft);
}

#[test]
fn membership_is_a_register_that_converges_and_moving_a_bundle_never_moves_its_members() {
    let fixture = Fixture::new(2);
    let mut left = fixture.state();
    let task = task_id(&fixture.apply(&mut left, 0, 2_000, create("a")));
    let first = bundle_id(&fixture.apply(
        &mut left,
        0,
        2_001,
        create_bundle("first", BundleState::Open),
    ));
    let second = bundle_id(&fixture.apply(
        &mut left,
        0,
        2_002,
        create_bundle("second", BundleState::Open),
    ));
    let mut right = left.clone();
    let into_first = fixture.author(&left, 0, 3_000, put_in_bundle(task, Some(first)));
    let into_second = fixture.author(&right, 1, 3_500, put_in_bundle(task, Some(second)));
    for event in [&into_first, &into_second] {
        left.receive(event.clone(), Trust::Untrusted).unwrap();
    }
    for event in [&into_second, &into_first] {
        right.receive(event.clone(), Trust::Untrusted).unwrap();
    }
    assert_eq!(left, right);
    assert!(members(&left, first).is_empty());
    assert_eq!(members(&left, second), [task]);
    assert_eq!(left.bundle_of(task_ref(&left, task)).unwrap().id(), second);

    fixture.apply(&mut left, 0, 4_000, bundle_moved(second, BundleState::Done));
    assert_eq!(state_of(&left, task), TaskState::Open);

    fixture.apply(&mut left, 0, 4_001, put_in_bundle(task, None));
    assert!(members(&left, second).is_empty());
    assert!(left.bundle_of(task_ref(&left, task)).is_none());
}

fn task_ref(state: &State, task: TaskId) -> &crate::item::Task {
    state.task_including_archived(task).unwrap()
}

fn state_of(state: &State, task: TaskId) -> TaskState {
    task_ref(state, task).state()
}

#[test]
fn a_task_joins_only_a_bundle_in_the_causal_past_of_the_edit() {
    let fixture = Fixture::new(2);
    let mut left = fixture.state();
    let task = task_id(&fixture.apply(&mut left, 0, 2_000, create("a")));
    let mut right = left.clone();
    let bundle = bundle_id(&fixture.apply(
        &mut right,
        1,
        2_001,
        create_bundle("unseen", BundleState::Open),
    ));
    // Authored where the bundle is not known, then received where it is.
    let edit = fixture.author(&left, 0, 2_002, put_in_bundle(task, Some(bundle)));
    assert_eq!(
        right.receive(edit, Trust::Untrusted).map(|_| ()),
        Err(Invalid::BundleOutsideCausalPast(bundle))
    );
}

#[test]
fn a_task_is_created_only_with_a_bundle_and_dependencies_in_its_causal_past() {
    let fixture = Fixture::new(2);
    let left = fixture.state();
    let mut right = left.clone();
    let bundle = bundle_id(&fixture.apply(
        &mut right,
        1,
        2_000,
        create_bundle("unseen", BundleState::Open),
    ));
    let task = task_id(&fixture.apply(&mut right, 1, 2_001, create("unseen")));
    // Authored where neither is known, then received where both are.
    let in_bundle = fixture.author(&left, 0, 2_002, create_placed("a", Some(bundle), &[]));
    let dependent = fixture.author(&left, 0, 2_002, create_placed("b", None, &[task]));
    assert_eq!(
        right
            .clone()
            .receive(in_bundle, Trust::Untrusted)
            .map(|_| ()),
        Err(Invalid::BundleOutsideCausalPast(bundle))
    );
    assert_eq!(
        right.receive(dependent, Trust::Untrusted).map(|_| ()),
        Err(Invalid::TaskOutsideCausalPast(task))
    );
}

#[test]
fn a_task_created_in_a_draft_bundle_or_with_a_dependency_is_never_ready_before_its_time() {
    use crate::graph::{HeldBy, Readiness};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_000,
        create_bundle("plan", BundleState::Draft),
    ));
    let first = task_id(&fixture.apply(
        &mut state,
        0,
        2_001,
        create_placed("first", Some(bundle), &[]),
    ));
    assert_eq!(members(&state, bundle), [first]);
    assert_eq!(
        state.readiness(&state.dependency_graph(), task_ref(&state, first)),
        Some(Readiness::Held(HeldBy::Bundle(bundle)))
    );
    let second = task_id(&fixture.apply(
        &mut state,
        0,
        2_002,
        create_placed("second", None, &[first]),
    ));
    assert_eq!(
        state.readiness(&state.dependency_graph(), task_ref(&state, second)),
        Some(Readiness::Blocked)
    );
    fixture.apply(&mut state, 0, 2_003, moved(first, TaskState::Done));
    assert_eq!(
        state.readiness(&state.dependency_graph(), task_ref(&state, second)),
        Some(Readiness::Ready)
    );
}

#[test]
fn the_author_checks_bundle_states_archiving_and_membership() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    assert_eq!(
        state.check_policy(&create_bundle("late", BundleState::Done)),
        Err(PolicyViolation::BundleCreatedInState(BundleState::Done))
    );
    assert_eq!(
        state.check_policy(&create_bundle(" ", BundleState::Open)),
        Err(PolicyViolation::EmptyTitle)
    );
    let task = task_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_001,
        create_bundle("plan", BundleState::Open),
    ));
    assert_eq!(
        state.check_policy(&archive(bundle)),
        Err(PolicyViolation::BundleArchiveRequiresTerminal {
            state: BundleState::Open
        })
    );
    fixture.apply(&mut state, 0, 2_002, put_in_bundle(task, Some(bundle)));
    fixture.apply(
        &mut state,
        0,
        2_003,
        bundle_moved(bundle, BundleState::Done),
    );
    fixture.apply(&mut state, 0, 2_004, archive(bundle));
    // Its members are not archived with it.
    assert!(state.live_tasks().any(|live| live.id() == task));
    assert_eq!(
        state.check_policy(&put_in_bundle(task, Some(bundle))),
        Err(PolicyViolation::BundleArchived(bundle))
    );
    assert_eq!(
        state.check_policy(&create_placed("late", Some(bundle), &[])),
        Err(PolicyViolation::BundleArchived(bundle))
    );
    fixture.apply(&mut state, 0, 2_005, unarchive(bundle));
    assert_eq!(
        state.check_policy(&put_in_bundle(task, Some(bundle))),
        Ok(())
    );
}

#[test]
fn a_bundle_that_is_not_open_holds_its_open_members() {
    use crate::graph::{HeldBy, Readiness};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = task_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_001,
        create_bundle("plan", BundleState::Draft),
    ));
    let readiness =
        |state: &State| state.readiness(&state.dependency_graph(), task_ref(state, task));
    assert_eq!(readiness(&state), Some(Readiness::Ready));
    fixture.apply(&mut state, 0, 2_002, put_in_bundle(task, Some(bundle)));
    assert_eq!(
        readiness(&state),
        Some(Readiness::Held(HeldBy::Bundle(bundle)))
    );
    assert!(state.ready_items().is_empty());
    fixture.apply(
        &mut state,
        0,
        2_003,
        bundle_moved(bundle, BundleState::Open),
    );
    assert_eq!(readiness(&state), Some(Readiness::Ready));
    for terminal in [BundleState::Done, BundleState::Cancelled] {
        fixture.apply(&mut state, 0, 2_004, bundle_moved(bundle, terminal));
        assert_eq!(
            readiness(&state),
            Some(Readiness::Held(HeldBy::Bundle(bundle)))
        );
    }
}

#[test]
fn a_comment_on_a_bundle_is_plain_and_references_resolve_to_bundles() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = task_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let bundle = bundle_id(&fixture.apply(
        &mut state,
        0,
        2_001,
        create_bundle("plan", BundleState::Open),
    ));
    let said: crate::id::CommentId = fixture
        .apply(
            &mut state,
            0,
            2_002,
            comment(bundle, "Start with the parser"),
        )
        .id()
        .into();
    assert!(
        state
            .item(bundle.into())
            .unwrap()
            .comments()
            .contains_key(&said)
    );

    let blocker = fixture.author(&state, 0, 2_003, {
        let crate::event::EventBody::Commented(mut on_bundle) = comment(bundle, "stop") else {
            unreachable!()
        };
        on_bundle.kind = crate::event::CommentKind::Blocker;
        crate::event::EventBody::Commented(on_bundle)
    });
    assert_eq!(
        state.receive(blocker, Trust::Untrusted).map(|_| ()),
        Err(Invalid::BundleCommentNotPlain)
    );

    let text = format!("Part of #{}", bundle.short());
    fixture.apply(&mut state, 0, 2_004, comment(task, &text));
    let backlinks: Vec<_> = state
        .backlinks(bundle.into())
        .into_iter()
        .map(|link| link.from.item)
        .collect();
    assert_eq!(backlinks, [crate::id::ItemId::from(task)]);
}
