use crate::event::{Change, CommentKind};
use crate::id::{BundleId, HashId, SessionId, TaskId};
use crate::identity::Actor;
use crate::item::{BundleState, TaskEntry, TaskState};
use crate::lifecycle::{
    AfterEnd, AfterFailedChecks, AfterPullRequest, AfterStop, AtOrigin, Closing, ClosingNote,
    Finish, Interruption, MergeFailure, MergePlan, Mergeable, OriginWait, OriginWork,
    PullRequestState, SessionEnd, TurnOutcome,
};
use crate::session::{CommitId, EndReason, MachineFault, SessionRole, Verdict};
use crate::state::State;
use crate::supervision::WaitsOn;
use crate::testing::*;
use crate::told::{Told, Untold};
use crate::validate::PolicyViolation;

fn commit() -> CommitId {
    CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap())
}

struct Scene {
    fixture: Fixture,
    state: State,
    clock: u64,
}

impl Scene {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        Self {
            fixture,
            state,
            clock: 3_000,
        }
    }

    fn apply(&mut self, body: crate::event::EventBody) -> crate::event::Event {
        self.clock += 1;
        self.fixture.apply(&mut self.state, 0, self.clock, body)
    }

    fn item(&mut self, body: crate::event::EventBody) -> TaskId {
        self.apply(body).id().into()
    }

    fn start(&mut self, item: TaskId) -> SessionId {
        self.apply(start_session("coder", item)).id().into()
    }

    fn end(&mut self, session: SessionId, reason: EndReason) {
        self.apply(end_session(session, reason));
    }

    fn submit(&mut self, session: SessionId) {
        self.apply(submit_session(session, commit()));
    }
}

#[test]
fn a_work_session_moves_its_item_to_active() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let task_session = scene.start(task);
    assert_eq!(
        scene.state.start_move(task_session),
        Some((task, TaskState::Active))
    );
}

#[test]
fn a_session_stopped_before_its_item_moved_leaves_the_item_where_it_was() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    assert_eq!(
        scene.state.after_end(session, EndReason::Cancelled, None),
        Some(AfterEnd::Nothing)
    );
    scene.end(session, EndReason::Cancelled);
    assert_eq!(scene.state.start_move(session), None);
    assert_eq!(scene.state.live_state(task), Some(TaskState::Open));
}

#[test]
fn ending_a_session_moves_its_item_by_why_it_ended() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let reviewed = scene.item(create_reviewed("careful", "standard"));
    let unreviewed = scene.item(create_reviewed("finding", "none"));
    let submitted = EndReason::Submitted;
    let after = |scene: &Scene, session, reason| {
        scene
            .state
            .after_end(session, reason, Some(commit()))
            .unwrap()
    };

    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    assert_eq!(
        after(&scene, session, submitted),
        AfterEnd::MergeThenDone {
            commit: commit(),
            wait_in: Some(TaskState::Review)
        }
    );
    scene.submit(session);

    let session = scene.start(reviewed);
    assert_eq!(
        after(&scene, session, submitted),
        AfterEnd::MoveTo(TaskState::Review)
    );
    scene.submit(session);

    let session = scene.start(unreviewed);
    assert_eq!(
        scene
            .state
            .after_end(session, EndReason::Submitted, None)
            .unwrap(),
        AfterEnd::MoveTo(TaskState::Done)
    );
    scene.end(session, EndReason::Released);

    let doubted = scene.item(create_reviewed("unsure", "manual"));
    let session = scene.start(doubted);
    assert_eq!(
        scene
            .state
            .after_end(session, EndReason::Submitted, None)
            .unwrap(),
        AfterEnd::MoveTo(TaskState::Review),
        "work without commits under review is not done yet"
    );
    scene.end(session, EndReason::Released);

    let blocked = scene.start(task);
    for reason in [
        EndReason::Released,
        EndReason::TimedOut,
        EndReason::Failed,
        EndReason::Cancelled,
    ] {
        scene.apply(moved(task, TaskState::Active));
        assert_eq!(
            after(&scene, blocked, reason),
            AfterEnd::MoveTo(TaskState::Open),
            "{reason:?}"
        );
    }
    assert_eq!(
        after(&scene, blocked, EndReason::Supervised),
        AfterEnd::Nothing
    );
}

#[test]
fn an_item_that_is_not_being_worked_on_stays_where_it_is() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Done));
    assert_eq!(
        scene.state.after_end(session, EndReason::Failed, None),
        Some(AfterEnd::Nothing),
        "a stale session does not reopen finished work"
    );
}

#[test]
fn an_item_another_session_holds_is_not_reopened() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    scene.apply(moved(task, TaskState::Active));
    let _first = scene.start(task);
    let second = scene.start(task);
    assert_eq!(
        scene.state.after_end(second, EndReason::Cancelled, None),
        Some(AfterEnd::Nothing),
        "the earlier session holds the task, the later one gives way"
    );
}

#[test]
fn a_session_that_lost_its_claim_ends_like_an_interruption() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    scene.apply(moved(task, TaskState::Active));
    let first = scene.start(task);
    let second = scene.start(task);
    assert_eq!(
        scene.state.after_end(second, EndReason::Outclaimed, None),
        Some(AfterEnd::Nothing),
        "the earlier session holds the work"
    );
    scene.apply(end_session(second, EndReason::Outclaimed));
    assert_eq!(
        scene
            .state
            .after_end(first, EndReason::LeaseExpired, Some(commit())),
        Some(AfterEnd::MoveTo(TaskState::Open)),
        "nothing holds the work once it is taken over"
    );
    let closing = scene
        .state
        .closing(
            first,
            &SessionEnd::Interruption(Interruption::LeaseExpired),
            Some(commit()),
        )
        .unwrap();
    assert_eq!(closing.reason, EndReason::LeaseExpired);
    assert_eq!(
        closing.head, None,
        "another device takes the session over and cannot name its branch"
    );
    assert!(matches!(closing.actor, Actor::Daemon(_)));
}

#[test]
fn a_turn_continues_until_the_nudges_are_used_up() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let outcome = |scene: &Scene, used| scene.state.turn_outcome(session, used, 3, None);
    assert_eq!(outcome(&scene, 0), TurnOutcome::Continue);
    assert_eq!(outcome(&scene, 3), TurnOutcome::Continue);
    assert_eq!(outcome(&scene, 4), TurnOutcome::GiveUp);
}

#[test]
fn a_turn_closes_when_the_session_ended_or_the_item_is_blocked() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    for moved_on in [TaskState::Review, TaskState::Cancelled, TaskState::Draft] {
        scene.apply(moved(task, moved_on));
        assert_eq!(
            scene.state.turn_outcome(session, 0, 3, None),
            TurnOutcome::Close,
            "{moved_on}"
        );
    }

    scene.apply(moved(task, TaskState::Active));
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Continue
    );
    scene.end(session, EndReason::Released);
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Close
    );
}

/// Moving the task of a live work session to `draft` or `done` ends the session after its turn,
/// as `cancel` does. Opening it is refused until the session ended, so a task never shows
/// `open` while a session works on it.
#[test]
fn an_item_a_live_work_session_holds_cannot_be_opened() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let device = scene.fixture.devices[0].key();
    let principal = Actor::Principal(scene.fixture.founder.key());
    let open = moved(task, TaskState::Open);
    let held = Err(PolicyViolation::OpenWhileHeld {
        item: task,
        session,
    });
    assert_eq!(scene.state.check_actor(device, &principal, &open), held);
    let other = scene.item(create("other work"));
    let other_session = scene.start(other);
    let agent = scene.fixture.agent_actor("coder", other_session);
    assert_eq!(scene.state.check_actor(device, &agent, &open), held);
    for to in [TaskState::Draft, TaskState::Done, TaskState::Cancelled] {
        assert_eq!(
            scene
                .state
                .check_actor(device, &principal, &moved(task, to)),
            Ok(()),
            "{to}"
        );
    }

    scene.apply(moved(task, TaskState::Draft));
    assert_eq!(
        scene.state.check_actor(device, &principal, &open),
        held,
        "the session still holds the draft until its turn ends"
    );
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Close
    );
    assert_eq!(
        scene
            .state
            .after_end(session, EndReason::Cancelled, None)
            .unwrap(),
        AfterEnd::Nothing,
        "the task stays a draft"
    );
    scene.end(session, EndReason::Cancelled);
    assert_eq!(scene.state.check_actor(device, &principal, &open), Ok(()));
}

/// The daemon moves the task of an ending session back to `open` while the session still holds
/// it, so that the task is never ready in between.
#[test]
fn the_daemon_opens_the_item_of_a_session_that_ends() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let daemon = Actor::Daemon(scene.fixture.founder.key());
    let device = scene.fixture.devices[0].key();
    assert_eq!(
        scene
            .state
            .check_actor(device, &daemon, &moved(task, TaskState::Open)),
        Ok(())
    );
}

#[test]
fn a_turn_parks_while_the_item_waits_on_a_dependency() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let first = scene.item(create("pick a database"));
    scene.apply(depends_on(task, first));
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Park
    );

    scene.apply(moved(first, TaskState::Done));
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Continue
    );
}

#[test]
fn a_parked_session_stays_parked_while_a_hold_stands_and_a_working_one_goes_on() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let first = scene.item(create("pick a database"));
    scene.apply(depends_on(task, first));
    let device = scene.fixture.devices[0].key();
    let on_workforce = scene.apply(place_hold(crate::hold::HoldScope::Workforce));
    let on_device = scene.apply(place_hold(crate::hold::HoldScope::Device(device)));

    scene.apply(moved(first, TaskState::Done));
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Continue,
        "a turn that ends under a hold goes on"
    );
    assert_eq!(
        scene.state.parked_outcome(session, 3, None),
        TurnOutcome::Park,
        "nothing wakes a parked one"
    );
    scene.apply(lift_hold(&on_workforce));
    assert_eq!(
        scene.state.parked_outcome(session, 3, None),
        TurnOutcome::Park
    );
    scene.apply(lift_hold(&on_device));
    assert_eq!(
        scene.state.parked_outcome(session, 3, None),
        TurnOutcome::Continue
    );
}

#[test]
fn an_agent_finish_is_written_by_the_agent_and_an_interruption_by_the_daemon() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let by_agent = Actor::Agent {
        agent: scene.state.session(session).unwrap().agent().clone(),
        session,
    };
    let by_daemon = Actor::Daemon(scene.fixture.founder.key());
    let closing = |end| scene.state.closing(session, &end, Some(commit())).unwrap();

    let submitted = closing(SessionEnd::Finish(Finish::Submit {
        note: Some("done".to_string()),
        message: Some("Parse durations".to_string()),
    }));
    assert_eq!(
        submitted,
        Closing {
            reason: EndReason::Submitted,
            actor: by_agent.clone(),
            message: Some(ClosingNote {
                by: by_agent.clone(),
                kind: CommentKind::CommitMessage,
                text: "Parse durations".to_string(),
            }),
            note: Some(ClosingNote {
                by: by_agent.clone(),
                kind: CommentKind::Plain,
                text: "done".to_string(),
            }),
            head: Some(commit()),
        }
    );
    let released = closing(SessionEnd::Finish(Finish::Release { note: None }));
    assert_eq!(
        (released.reason, released.actor),
        (EndReason::Released, by_agent)
    );
    let stopped = closing(SessionEnd::Interruption(Interruption::Stop(
        AfterStop::Hold,
    )));
    assert_eq!(
        (stopped.reason, stopped.actor, stopped.note),
        (EndReason::Cancelled, by_daemon.clone(), None)
    );
    let failed = closing(SessionEnd::Interruption(Interruption::Failed {
        because: "the harness exited".to_string(),
    }));
    assert_eq!(
        failed.note.map(|note| note.text).as_deref(),
        Some("The session failed: the harness exited")
    );
}

fn stop(note: Option<&str>) -> SessionEnd {
    SessionEnd::Interruption(Interruption::Stop(AfterStop::Block {
        note: note.map(str::to_string),
    }))
}

#[test]
fn a_stop_leaves_a_blocker_by_the_principal_that_waits_on_them_and_not_on_a_supervisor() {
    let mut scene = Scene::new();
    scene.apply(define_supervisor("boss"));
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));

    let silent = scene
        .state
        .closing(session, &stop(Some("  ")), None)
        .unwrap();
    let stopped = format!("@ada stopped the work session {} of coder", session.short());
    assert_eq!(silent.note.unwrap().text, format!("{stopped}."));
    let closing = scene
        .state
        .closing(session, &stop(Some("wrong crate, ask @grace")), None)
        .unwrap();
    assert_eq!(closing.actor, Actor::Daemon(scene.fixture.founder.key()));
    let note = closing.note.unwrap();
    assert_eq!(
        note,
        ClosingNote {
            by: scene.fixture.founder_actor(),
            kind: CommentKind::Blocker,
            text: format!("{stopped}: wrong crate, ask @grace"),
        }
    );

    scene.apply(blocker(task, &note.text));
    let waits_on: Vec<_> = scene
        .state
        .standing_blockers()
        .into_iter()
        .map(|blocker| blocker.waits_on)
        .collect();
    assert_eq!(waits_on, [WaitsOn::Principal(scene.fixture.founder.key())]);
}

#[test]
fn a_stop_leaves_no_blocker_on_work_that_moved_on() {
    for state in [
        TaskState::Draft,
        TaskState::Review,
        TaskState::Done,
        TaskState::Cancelled,
    ] {
        let mut scene = Scene::new();
        let task = scene.item(create("work"));
        let session = scene.start(task);
        scene.apply(moved(task, state));
        let closing = scene.state.closing(session, &stop(None), None).unwrap();
        assert_eq!(closing.reason, EndReason::Cancelled);
        assert_eq!(closing.note, None, "{state}");
    }
}

#[test]
fn a_stop_of_a_supervisor_leaves_no_blocker_on_a_finished_task() {
    for (state, leaves_blocker) in [
        (TaskState::Open, true),
        (TaskState::Done, false),
        (TaskState::Cancelled, false),
    ] {
        let mut scene = Scene::new();
        let task = scene.item(create("work"));
        let started = scene.apply(crate::event::EventBody::SessionStarted(
            crate::event::SessionStarted {
                agent: crate::name::AgentName::new("coder").unwrap(),
                task,
                role: SessionRole::Supervise,
            },
        ));
        if state != TaskState::Open {
            scene.apply(moved(task, state));
        }
        let closing = scene
            .state
            .closing(started.id().into(), &stop(None), None)
            .unwrap();
        assert_eq!(closing.note.is_some(), leaves_blocker, "{state}");
    }
}

const MACHINE_FAULTS: [MachineFault; 3] = [
    MachineFault::LoginLapsed,
    MachineFault::NoSpace,
    MachineFault::HarnessUnreachable,
];

#[test]
fn a_fault_of_the_machine_ends_the_session_with_it_and_without_a_comment() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let by_daemon = Actor::Daemon(scene.fixture.founder.key());
    for fault in MACHINE_FAULTS {
        let session = scene.start(task);
        scene.apply(moved(task, TaskState::Active));
        let closing = scene
            .state
            .closing(
                session,
                &SessionEnd::Interruption(Interruption::MachineFault(fault)),
                None,
            )
            .unwrap();
        assert_eq!(
            closing,
            Closing {
                reason: EndReason::MachineFault(fault),
                actor: by_daemon.clone(),
                message: None,
                note: None,
                head: None,
            },
            "the inbox says what is wrong, not a comment per session"
        );
        assert_eq!(
            scene.state.after_end(session, closing.reason, closing.head),
            Some(AfterEnd::MoveTo(TaskState::Open)),
            "{fault:?}"
        );
        scene.end(session, closing.reason);
        scene.apply(moved(task, TaskState::Open));
    }
}

#[test]
fn a_turn_on_a_machine_at_fault_ends_the_session_without_using_up_the_nudges() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    for fault in MACHINE_FAULTS {
        for used in [1, 4] {
            assert_eq!(
                scene.state.turn_outcome(session, used, 3, Some(fault)),
                TurnOutcome::MachineFault(fault)
            );
        }
    }
    scene.apply(moved(task, TaskState::Review));
    assert_eq!(
        scene
            .state
            .turn_outcome(session, 0, 3, Some(MachineFault::NoSpace)),
        TurnOutcome::Close,
        "a task that moved on is closed as before"
    );
}

#[test]
fn giving_up_says_what_was_missing_and_quotes_the_agent_shortened() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let gave_up = |last_message: String| {
        scene
            .state
            .closing(
                session,
                &SessionEnd::Interruption(Interruption::GaveUp {
                    turns: 3,
                    last_message,
                }),
                None,
            )
            .unwrap()
    };
    let silent = gave_up("  ".to_string());
    assert_eq!(silent.reason, EndReason::Released);
    assert_eq!(
        silent.note.map(|note| note.text).as_deref(),
        Some("Gave up: 3 turns in a row without a new commit.")
    );
    let long = gave_up("é".repeat(700)).note.unwrap().text;
    assert!(long.ends_with(&format!("{}…", "é".repeat(600))), "{long}");
}

#[test]
fn work_that_conflicts_reopens_and_work_that_may_merge_later_waits_in_review() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    assert_eq!(
        scene.state.after_failed_merge(task, MergeFailure::Conflict),
        Some(TaskState::Open)
    );
    assert_eq!(
        scene
            .state
            .after_failed_merge(task, MergeFailure::Transient),
        Some(TaskState::Review)
    );
}

#[test]
fn work_rebases_at_submit_until_it_is_approved() {
    let mut scene = Scene::new();
    let task = scene.item(create_reviewed("careful", "standard"));
    let first = scene.start(task);
    assert!(scene.state.rebases_at_submit(first));
    let review = scene
        .apply(start_review("coder", task, commit()))
        .id()
        .into();
    assert!(
        !scene.state.rebases_at_submit(review),
        "only work is rebased"
    );
    scene.apply(moved(task, TaskState::Review));
    assert!(
        !scene.state.rebases_at_submit(first),
        "work that was moved on to review is not rewritten"
    );
    scene.submit(first);

    // Sent back by its review.
    scene.apply(verdict(task, commit(), Verdict::RequestChanges));
    scene.apply(moved(task, TaskState::Open));
    let again = scene.start(task);
    assert!(scene.state.rebases_at_submit(again));
    scene.apply(moved(task, TaskState::Review));
    scene.submit(again);

    // Approved, it waits in review for its merge and is never rewritten.
    scene.apply(verdict(task, commit(), Verdict::Approve));
    let waiting = scene.start(task);
    assert!(!scene.state.rebases_at_submit(waiting));
    scene.end(waiting, EndReason::Released);

    // Sent back by the merge's conflict, it is rebased at the next submit.
    scene.apply(moved(task, TaskState::Open));
    let after_conflict = scene.start(task);
    assert!(scene.state.rebases_at_submit(after_conflict));
}

impl Scene {
    /// Applies `body` as the daemon, which does not count as the principal acting on a task.
    fn apply_by_daemon(&mut self, body: crate::event::EventBody) -> crate::event::Event {
        self.clock += 1;
        let actor = Actor::Daemon(self.fixture.founder_actor().principal());
        let event = self
            .fixture
            .author_as(&self.state, 0, actor, self.clock, body);
        self.state
            .receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
        event
    }

    /// A submission of work, whose checks then fail if `failed_run`.
    fn submit_and_fail_checks(&mut self, item: TaskId, failed_run: bool) {
        let session = self
            .apply_by_daemon(start_session("coder", item))
            .id()
            .into();
        self.apply_by_daemon(submit_session(session, commit()));
        if failed_run {
            let failed = self.apply_by_daemon(check_failure(item, "checks failed"));
            // The agent fixes it before it submits again.
            let fixed = resolving(item, "fixed", &[failed.id().into()]);
            self.apply_by_daemon(fixed);
        }
    }
}

#[test]
fn failed_checks_send_work_back_twice_before_the_principal_decides() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let back_to_work = AfterFailedChecks::BackToWork {
        to: TaskState::Open,
    };
    assert_eq!(scene.state.failed_check_runs(task), 0);
    assert_eq!(scene.state.after_failed_checks(task), back_to_work);

    scene.submit_and_fail_checks(task, true);
    assert_eq!(scene.state.failed_check_runs(task), 1);
    assert_eq!(scene.state.after_failed_checks(task), back_to_work);

    scene.submit_and_fail_checks(task, true);
    assert_eq!(scene.state.failed_check_runs(task), 2);
    assert_eq!(
        scene.state.after_failed_checks(task),
        AfterFailedChecks::WaitsForPrincipal { runs: 2 }
    );

    // Once the principal acts on the task, the count starts again.
    scene.apply(comment(task, "go on"));
    assert_eq!(scene.state.failed_check_runs(task), 0);
    assert_eq!(scene.state.after_failed_checks(task), back_to_work);
    scene.submit_and_fail_checks(task, true);
    assert_eq!(scene.state.failed_check_runs(task), 1);
}

#[test]
fn change_requests_of_others_are_not_failed_checks() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    scene.submit_and_fail_checks(task, false);
    let principal = scene.apply(change_request(task, "rename it"));
    scene.apply(resolving(task, "done", &[principal.id().into()]));
    scene.apply_by_daemon(change_request(task, "from the daemon, but not a check"));
    assert_eq!(scene.state.failed_check_runs(task), 0);
}

#[test]
fn work_with_an_open_blocker_waits_to_merge_and_the_inbox_shows_the_blocker() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Review));
    scene.submit(session);
    assert_eq!(scene.state.pending_merges().len(), 1);

    let blocker = scene.apply_by_daemon(blocker(task, "main itself fails `clippy`"));
    assert!(scene.state.pending_merges().is_empty());
    let waiting: Vec<_> = scene
        .state
        .inbox(scene.fixture.founder.key())
        .into_iter()
        .map(|entry| entry.waiting)
        .collect();
    assert_eq!(
        waiting,
        [crate::inbox::Waiting::Blocker {
            comment: blocker.id().into()
        }]
    );

    scene.apply(resolving(task, "fixed on main", &[blocker.id().into()]));
    assert_eq!(scene.state.pending_merges().len(), 1);
}

#[test]
fn a_merge_is_planned_from_what_the_item_already_went_through() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let plan = |scene: &Scene| {
        let state = &scene.state;
        let Some(TaskEntry::Live(item)) = state.task(task) else {
            panic!("the task is live");
        };
        MergePlan::of(item, commit())
    };
    assert_eq!(plan(&scene), MergePlan::Merge);

    scene.apply(merged(task, commit(), commit()));
    assert_eq!(plan(&scene), MergePlan::MoveToDone);

    scene.apply(moved(task, TaskState::Done));
    assert_eq!(plan(&scene), MergePlan::Nothing);
}

#[test]
fn only_a_live_work_session_with_a_waiting_item_waits() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    assert!(
        !scene
            .state
            .session_waits(session, &scene.state.dependency_graph())
    );

    let first = scene.item(create("pick a database"));
    scene.apply(depends_on(task, first));
    assert!(
        scene
            .state
            .session_waits(session, &scene.state.dependency_graph())
    );
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Park
    );

    scene.end(session, EndReason::Released);
    assert!(
        !scene
            .state
            .session_waits(session, &scene.state.dependency_graph())
    );
}

#[test]
fn a_refusal_names_the_item_short_and_the_session_that_holds_it() {
    let mut scene = Scene::new();
    let item = scene.item(create("Busy"));
    assert_eq!(
        scene.state.ensure_unclaimed(item, &SessionRole::Work),
        Ok(())
    );
    let session = scene.start(item);
    let holder = scene
        .state
        .actor_label(&scene.fixture.agent_actor("coder", session));
    assert!(
        holder.ends_with(&format!("/coder/{}", session.short())),
        "{holder}"
    );
    let refused = scene
        .state
        .ensure_unclaimed(item, &SessionRole::Work)
        .unwrap_err();
    assert_eq!(
        refused.remedy().to_string(),
        "stop it first: `wf session stop`"
    );
    assert_eq!(
        refused.to_string(),
        format!(
            "#{} already has a live work session, {holder}",
            item.short()
        )
    );
}

/// The texts of the comments of a scene, by what they were written as.
struct Texts(std::collections::BTreeMap<crate::id::CommentId, String>);

impl crate::brief::Sources for Texts {
    fn text(&self, comment: crate::id::CommentId) -> Option<String> {
        self.0.get(&comment).cloned()
    }

    fn branch(&self, _item: TaskId) -> String {
        String::new()
    }

    fn diff(&self, _target: &str, _commit: CommitId) -> String {
        String::new()
    }
}

impl Scene {
    /// Writes `body` as the principal and remembers its `text`.
    fn say(
        &mut self,
        texts: &mut Texts,
        body: crate::event::EventBody,
        text: &str,
    ) -> crate::id::CommentId {
        let written = self.apply(body).id().into();
        texts.0.insert(written, text.to_string());
        written
    }

    /// Writes `body` as the agent of `session` and remembers its `text`.
    fn say_as_agent(
        &mut self,
        texts: &mut Texts,
        session: SessionId,
        body: crate::event::EventBody,
        text: &str,
    ) {
        let written = self.apply_as_agent(session, body);
        texts.0.insert(written.id().into(), text.to_string());
    }

    /// Writes `body` as the agent of `session`.
    fn apply_as_agent(
        &mut self,
        session: SessionId,
        body: crate::event::EventBody,
    ) -> crate::event::Event {
        use crate::state::Trust;
        self.clock += 1;
        let actor = self.fixture.agent_actor("coder", session);
        let written = self
            .fixture
            .author_as(&self.state, 0, actor, self.clock, body);
        self.state
            .receive(written.clone(), Trust::Untrusted)
            .unwrap();
        written
    }
}

#[test]
fn a_session_that_asked_a_blocker_since_it_was_prompted_resumes_as_waiting() {
    use crate::lifecycle::Resume;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let prompted = scene.clock;
    assert_eq!(
        scene.state.resume_after_restart(session, prompted),
        Resume::AfterRestart
    );

    scene.say_as_agent(
        &mut texts,
        session,
        blocker(task, "which crate?"),
        "which crate?",
    );
    assert_eq!(
        scene.state.resume_after_restart(session, prompted),
        Resume::AfterWait
    );
    assert_eq!(
        scene.state.resume_after_restart(session, scene.clock + 1),
        Resume::AfterRestart,
        "a blocker from an earlier turn was answered already"
    );
}

#[test]
fn a_session_is_told_what_others_wrote_on_its_item_and_what_mentions_it_elsewhere() {
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    scene.apply(define_agent("other"));
    let task = scene.item(create("work"));
    let elsewhere = scene.item(create("elsewhere"));
    let session = scene.start(task);
    let mut say = |item: TaskId, text: &str| scene.say(&mut texts, comment(item, text), text);
    let on_the_item = say(task, "on the task");
    let mentions_agent = say(elsewhere, "@ada/coder see this");
    let mentions_session = say(
        elsewhere,
        &format!("@ada/coder/{} and you", session.short()),
    );
    say(elsewhere, "nobody");
    say(elsewhere, "@ada and @ada/other");
    scene.say_as_agent(&mut texts, session, comment(task, "my own"), "my own");
    let written = [on_the_item, mentions_agent, mentions_session];

    let for_it: Vec<_> = scene
        .state
        .written_for(session)
        .into_iter()
        .map(|written| written.comment)
        .collect();
    assert_eq!(for_it, written);

    let told = Told {
        comments: [written[0]].into(),
        ..scene.state.told_in_brief(session)
    };
    let untold: Vec<_> = scene
        .state
        .untold(session, &told)
        .comments
        .into_iter()
        .map(|written| written.comment)
        .collect();
    assert_eq!(untold, written[1..]);
}

#[test]
fn a_mention_on_a_bundle_is_told_once_to_a_live_session() {
    use crate::brief::{during_turn_text, with_untold};
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let bundle = BundleId::from(scene.apply(create_bundle("plan", BundleState::Open)).id());
    scene.apply(edit(task, Change::Bundle(Some(bundle))));
    let session = scene.start(task);
    let mut told = scene.state.told_in_brief(session);

    scene.say(&mut texts, comment(bundle, "nobody"), "nobody");
    assert!(
        scene.state.untold(session, &told).is_empty(),
        "a comment without a mention is told to nobody, also not to a session on a member"
    );

    let to_session = format!("@ada/coder/{} and you", session.short());
    for text in ["@ada/coder mind the API", &to_session] {
        let written = scene.say(&mut texts, comment(bundle, text), text);
        let line = format!(
            "- @ada on #{} plan (comment {}): {text}",
            bundle.short(),
            written.short()
        );
        let untold = scene.state.untold(session, &told);
        let during = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
        assert!(during.contains(&line), "{during}");
        let after = with_untold(&scene.state, session, &untold, &texts, "Continue.".into());
        assert_eq!(
            after,
            format!("Written for you during your turn:\n{line}\n\nContinue.")
        );
        told.extend(untold.told());
        assert!(scene.state.untold(session, &told).is_empty(), "told once");
    }

    // What the session wrote itself is not told to one that goes on in its conversation.
    let own = "@ada/coder keep this in mind";
    scene.say_as_agent(&mut texts, session, comment(bundle, own), own);
    assert!(scene.state.untold(session, &told).is_empty());
    scene.end(session, EndReason::Released);
    let next = scene.start(task);
    let told = scene.state.told_in_conversation(session, told);
    assert_eq!(scene.state.untold(next, &told).comments, []);
}

#[test]
fn a_mention_on_a_bundle_is_in_the_brief_of_the_agents_next_session_only() {
    use crate::brief::Brief;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let bundle = BundleId::from(scene.apply(create_bundle("plan", BundleState::Open)).id());
    for text in ["@coder mind the API", "nobody"] {
        scene.say(&mut texts, comment(bundle, text), text);
    }
    let first = scene.start(task);
    let brief = Brief::of(&scene.state, first, &texts).unwrap().render();
    assert!(
        brief.contains(&format!(
            "## Mentions of you elsewhere\n\n- @ada on #{} plan: @coder mind the API\n",
            bundle.short()
        )),
        "{brief}"
    );
    assert!(!brief.contains("nobody"), "{brief}");
    let told = scene.state.told_in_brief(first);
    assert!(scene.state.untold(first, &told).is_empty(), "told once");

    scene.end(first, EndReason::Released);
    let second = scene.start(task);
    let brief = Brief::of(&scene.state, second, &texts).unwrap().render();
    assert!(!brief.contains("mind the API"), "{brief}");
}

#[test]
fn mentions_of_the_agent_before_its_previous_session_started_are_not_for_the_next() {
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let elsewhere = scene.item(create("elsewhere"));
    scene.say(
        &mut texts,
        comment(elsewhere, "@coder long ago"),
        "long ago",
    );
    let first = scene.start(task);
    assert_eq!(scene.state.written_for(first).len(), 1, "no session before");
    scene.say(&mut texts, comment(elsewhere, "@coder lately"), "lately");
    scene.end(first, EndReason::Released);
    let second = scene.start(task);
    let for_second = scene.state.written_for(second);
    assert_eq!(for_second.len(), 1);
    assert_eq!(texts.0[&for_second[0].comment], "lately");
}

#[test]
fn a_session_without_told_comments_kept_was_told_what_came_before_its_last_prompt() {
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.say(&mut texts, comment(task, "before"), "before");
    let prompted = scene.clock;
    scene.say(&mut texts, comment(task, "after"), "after");
    let told = scene.state.told_before(session, prompted);
    let untold = scene.state.untold(session, &told);
    assert_eq!(untold.comments.len(), 1);
    assert_eq!(texts.0[&untold.comments[0].comment], "after");
    assert_eq!(untold.body, None, "the body was written before");
}

#[test]
fn a_restarted_session_is_told_what_it_was_not_told() {
    use crate::brief::restarted_text;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.say(&mut texts, comment(task, "earlier note"), "earlier note");
    let told = scene.state.told_in_brief(session);
    let quiet = restarted_text(
        &scene.state,
        session,
        &scene.state.untold(session, &told),
        &texts,
    );
    assert!(!quiet.contains("Written for you since"), "{quiet}");
    assert!(quiet.ends_with("Continue."), "{quiet}");

    scene.say_as_agent(&mut texts, session, comment(task, "my own"), "my own");
    scene.say(&mut texts, change_request(task, "use serde"), " use serde ");
    let untold = scene.state.untold(session, &told);
    let text = restarted_text(&scene.state, session, &untold, &texts);
    assert!(
        text.contains(&format!(
            "Written for you since:\n- @ada (change request {}): use serde",
            untold.comments[0].comment.short()
        )),
        "{text}"
    );
    assert!(
        !text.contains("earlier note") && !text.contains("my own"),
        "{text}"
    );
}

#[test]
fn a_resumed_session_is_told_the_answers_and_what_its_dependencies_left() {
    use crate::brief::resumed_text;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let first = scene.item(create("pick a database"));
    scene.apply(depends_on(task, first));
    let session = scene.start(task);
    scene.say(&mut texts, comment(task, "old"), "old");
    let told = scene.state.told_in_brief(session);
    scene.say_as_agent(
        &mut texts,
        session,
        blocker(task, "which one?"),
        "which one?",
    );
    scene.say(&mut texts, comment(task, "sqlite"), "sqlite");
    scene.say(
        &mut texts,
        comment(first, "chose postgres"),
        "chose postgres",
    );

    let untold = scene.state.untold(session, &told);
    let text = resumed_text(&scene.state, session, &untold, &texts);
    assert!(
        text.starts_with("What you were waiting for is resolved.\nWritten for you meanwhile:"),
        "{text}"
    );
    assert!(text.contains(": sqlite"), "{text}");
    assert!(
        text.contains(&format!(
            "#{} pick a database: chose postgres",
            first.short()
        )),
        "{text}"
    );
    assert!(
        !text.contains("old") && !text.contains("which one?"),
        "{text}"
    );
    assert!(text.ends_with("\nContinue."), "{text}");
}

#[test]
fn the_prompt_at_the_end_of_a_turn_tells_the_comments_from_elsewhere_by_their_item() {
    use crate::brief::with_untold;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let elsewhere = scene.item(create("elsewhere"));
    let session = scene.start(task);
    assert_eq!(
        with_untold(
            &scene.state,
            session,
            &Untold::default(),
            &texts,
            "Continue.".into()
        ),
        "Continue."
    );
    scene.say(
        &mut texts,
        comment(elsewhere, "@coder mind the API"),
        "@coder mind the API",
    );
    let untold = scene
        .state
        .untold(session, &scene.state.told_in_brief(session));
    let untold = Untold {
        comments: scene.state.written_for(session),
        ..untold
    };
    let text = with_untold(&scene.state, session, &untold, &texts, "Continue.".into());
    assert_eq!(
        text,
        format!(
            "Written for you during your turn:\n- @ada on #{} elsewhere (comment {}): @coder mind the API\n\nContinue.",
            elsewhere.short(),
            untold.comments[0].comment.short()
        )
    );
}

#[test]
fn a_session_is_told_an_edit_of_its_item_body_by_someone_else_once() {
    use crate::brief::with_untold;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let mut told = scene.state.told_in_brief(session);
    assert!(
        scene.state.untold(session, &told).is_empty(),
        "the brief told the body"
    );

    scene.apply(edit(
        task,
        Change::Body("Use sqlite.\n\n- [ ] migrate".into()),
    ));
    let untold = scene.state.untold(session, &told);
    assert_eq!(untold.body.map(|edit| edit.item), Some(task));
    let text = with_untold(&scene.state, session, &untold, &texts, "Continue.".into());
    assert_eq!(
        text,
        format!(
            "Written for you during your turn:\n- @ada edited the body of #{}; it reads now:\n  \
             Use sqlite.\n  \n  - [ ] 1. migrate\n\nContinue.",
            task.short()
        )
    );

    told.extend(untold.told());
    assert!(scene.state.untold(session, &told).is_empty(), "told once");

    scene.say_as_agent(
        &mut texts,
        session,
        edit(task, Change::Body("Use postgres.".into())),
        "",
    );
    assert!(
        scene.state.untold(session, &told).is_empty(),
        "its own edit is not told to it"
    );
}

#[test]
fn a_working_session_is_told_that_it_came_while_it_works() {
    use crate::brief::during_turn_text;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let told = scene.state.told_in_brief(session);
    let nothing = scene.state.untold(session, &told);
    assert_eq!(
        during_turn_text(&scene.state, session, &nothing, &texts),
        None
    );
    scene.say(&mut texts, comment(task, "also docs"), "also docs");
    let untold = scene.state.untold(session, &told);
    let text = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
    assert!(text.contains("while you work:\n- @ada (comment "), "{text}");
    assert!(text.contains("): also docs"), "{text}");
    assert!(text.contains("Your turn goes on"), "{text}");
}

#[test]
fn a_submission_with_something_untold_says_what_it_is() {
    use crate::brief::untold_at_submit;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let told = scene.state.told_in_brief(session);
    scene.say(&mut texts, comment(task, "also docs"), "also docs");
    scene.apply(edit(task, Change::Body("Use sqlite.".into())));

    let untold = scene.state.untold(session, &told);
    let text = untold_at_submit(&scene.state, session, &untold, &texts);
    assert!(
        text.starts_with("Your submission was not sent to review"),
        "{text}"
    );
    assert!(text.contains(": also docs"), "{text}");
    assert!(text.contains("it reads now:\n  Use sqlite."), "{text}");
    assert!(text.contains("submit again"), "{text}");
}

#[test]
fn a_work_session_with_an_open_blocker_is_told_to_wait_or_to_resolve_it() {
    use crate::brief::{during_turn_text, untold_at_submit};
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let mut told = scene.state.told_in_brief(session);

    let question = "@ada this is about intent";
    let asked = scene.say(&mut texts, blocker(task, question), question);
    let untold = scene.state.untold(session, &told);
    let during = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
    let refused = untold_at_submit(&scene.state, session, &untold, &texts);
    for text in [&during, &refused] {
        assert!(text.contains(question), "{text}");
        assert!(text.contains("end your turn now"), "{text}");
        assert!(
            text.contains(&format!("--resolve {}", asked.short())),
            "{text}"
        );
        assert!(!text.contains("go on with your work"), "{text}");
        assert!(!text.contains("submit again"), "{text}");
    }
    told.extend(untold.told());

    // A comment that leaves the blocker open changes nothing about it.
    scene.say(&mut texts, comment(task, "looking"), "looking");
    let untold = scene.state.untold(session, &told);
    let during = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
    assert!(during.contains("end your turn now"), "{during}");
    told.extend(untold.told());

    scene.say(&mut texts, resolving(task, "yes", &[asked]), "yes");
    let untold = scene.state.untold(session, &told);
    let during = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
    assert!(during.contains("Your turn goes on"), "{during}");
    let refused = untold_at_submit(&scene.state, session, &untold, &texts);
    assert!(refused.contains("submit again"), "{refused}");
}

#[test]
fn a_submission_waits_for_the_blockers_of_agents_and_principals_but_not_of_the_daemon() {
    use crate::brief::untold_at_submit;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);

    scene.apply_by_daemon(blocker(task, "main itself fails `clippy`"));
    assert!(scene.state.blockers_of_submission(session).is_empty());
    let told = scene.state.told_in_brief(session);
    scene.say(&mut texts, comment(task, "a hint"), "a hint");
    let untold = scene.state.untold(session, &told);
    let refused = untold_at_submit(&scene.state, session, &untold, &texts);
    assert!(refused.contains("submit again"), "{refused}");

    let asked = scene.say(&mut texts, blocker(task, "which one?"), "which one?");
    assert_eq!(scene.state.blockers_of_submission(session), [asked]);
    scene.say(&mut texts, resolving(task, "this", &[asked]), "this");
    assert!(scene.state.blockers_of_submission(session).is_empty());
}

#[test]
fn a_supervise_session_goes_on_while_the_blocker_it_answers_is_open() {
    use crate::brief::during_turn_text;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    scene.say(&mut texts, blocker(task, "which one?"), "which one?");
    let session: SessionId = scene
        .apply(start_session_as("coder", task, SessionRole::Supervise))
        .id()
        .into();
    let told = scene.state.told_in_brief(session);
    scene.say(&mut texts, comment(task, "a hint"), "a hint");
    let untold = scene.state.untold(session, &told);
    let text = during_turn_text(&scene.state, session, &untold, &texts).unwrap();
    assert!(text.contains("Your turn goes on"), "{text}");
}

#[test]
fn the_brief_names_the_target_of_its_task() {
    use crate::brief::Brief;
    let mut scene = Scene::new();
    let texts = Texts(Default::default());
    let task = scene.item(into_target(create("work"), "release"));
    let session = scene.start(task);
    let brief = Brief::of(&scene.state, session, &texts).unwrap().render();
    assert!(brief.contains("started from `release`"), "{brief}");
}

#[test]
fn the_brief_lists_the_mentions_of_the_agent_elsewhere() {
    use crate::brief::Brief;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let elsewhere = scene.item(create("elsewhere"));
    scene.say(
        &mut texts,
        comment(elsewhere, "@coder mind the API"),
        "@coder mind the API",
    );
    let session = scene.start(task);
    let brief = Brief::of(&scene.state, session, &texts).unwrap().render();
    assert!(
        brief.contains(&format!(
            "## Mentions of you elsewhere\n\n- @ada on #{} elsewhere: @coder mind the API\n",
            elsewhere.short()
        )),
        "{brief}"
    );
}

#[test]
fn a_draft_of_an_agent_waits_in_the_inbox_until_the_principal_acts_on_it() {
    use crate::inbox::Waiting;
    let mut scene = Scene::new();
    let ada = scene.fixture.founder.key();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let mut drafts = Vec::new();
    for title in ["commented", "edited", "opened", "cancelled"] {
        let created = scene.apply_as_agent(session, create_in(title, TaskState::Draft));
        drafts.push(TaskId::from(created.id()));
    }
    let own = scene.item(create_in("the principal's own", TaskState::Draft));
    let waiting = |state: &State| {
        state
            .inbox(ada)
            .into_iter()
            .filter(|entry| entry.waiting == Waiting::Draft)
            .filter_map(|entry| state.task_id(entry.item))
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(waiting(&scene.state), drafts.iter().copied().collect());
    assert!(!waiting(&scene.state).contains(&own));
    let entry = scene
        .state
        .inbox(scene.fixture.founder.key())
        .into_iter()
        .find(|entry| entry.item == drafts[0])
        .unwrap();
    let what = scene.state.what_waits(&entry);
    assert!(what.starts_with("drafted by @ada/coder: "), "{what}");

    // Showing a task writes nothing; acting on it does.
    scene.apply(comment(drafts[0], "Good catch"));
    scene.apply(edit(drafts[1], Change::Title("clearer".into())));
    scene.apply(moved(drafts[2], TaskState::Open));
    scene.apply(moved(drafts[3], TaskState::Cancelled));
    assert!(
        waiting(&scene.state).is_empty(),
        "{:?}",
        waiting(&scene.state)
    );
}

#[test]
fn a_comment_that_mentions_the_principal_waits_in_the_inbox_until_they_act_on_the_item() {
    use crate::inbox::Waiting;
    let mut scene = Scene::new();
    let ada = scene.fixture.founder.key();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.say(
        &mut texts,
        comment(task, "@ada note to self"),
        "note to self",
    );
    scene.say_as_agent(
        &mut texts,
        session,
        comment(task, "no one named"),
        "no one named",
    );
    scene.say_as_agent(
        &mut texts,
        session,
        blocker(task, "@ada which crate?"),
        "which crate?",
    );
    scene.say_as_agent(
        &mut texts,
        session,
        comment(task, "@ada FYI the API changed"),
        "FYI",
    );
    let mentions = |state: &State| {
        state
            .inbox(ada)
            .into_iter()
            .filter(|entry| matches!(entry.waiting, Waiting::Mention { .. }))
            .collect::<Vec<_>>()
    };
    let waiting = mentions(&scene.state);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    let Waiting::Mention { comment: mention } = waiting[0].waiting else {
        unreachable!()
    };
    assert_eq!(texts.0[&mention], "FYI");
    assert!(
        scene
            .state
            .what_waits(&waiting[0])
            .starts_with(&format!("@ada/coder mentions you in {}", mention.short())),
        "{}",
        scene.state.what_waits(&waiting[0])
    );

    scene.say(&mut texts, comment(task, "Thanks"), "Thanks");
    assert!(
        mentions(&scene.state).is_empty(),
        "the principal acted on the task"
    );
}

#[test]
fn marking_the_mentions_read_up_to_a_comment_leaves_a_later_mention_waiting() {
    use crate::inbox::Waiting;
    let mut scene = Scene::new();
    let ada = scene.fixture.founder.key();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let mentions = |state: &State| {
        state
            .inbox(ada)
            .into_iter()
            .filter_map(|entry| {
                let Waiting::Mention { comment } = entry.waiting else {
                    return None;
                };
                Some(comment)
            })
            .collect::<Vec<_>>()
    };
    let touched = |state: &State| match state.task(task) {
        Some(TaskEntry::Live(live)) => live.item().principal_touched(),
        Some(TaskEntry::Archived(_)) | None => None,
    };
    scene.say_as_agent(&mut texts, session, comment(task, "@ada first"), "first");
    scene.say_as_agent(&mut texts, session, comment(task, "@ada second"), "second");
    let [first, second] = mentions(&scene.state)[..] else {
        panic!("{:?}", mentions(&scene.state))
    };
    let touched_before = touched(&scene.state);

    scene.apply(mentions_read(task, first));
    assert_eq!(mentions(&scene.state), vec![second]);
    scene.apply(mentions_read(task, second));
    scene.say_as_agent(&mut texts, session, comment(task, "@ada third"), "third");
    let waiting = mentions(&scene.state);
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(
        texts.0[&waiting[0]], "third",
        "a mention after the mark still waits"
    );
    scene.apply(mentions_read(task, first));
    assert_eq!(
        mentions(&scene.state),
        waiting,
        "an older mark does not undo a newer one"
    );
    assert_eq!(
        touched(&scene.state),
        touched_before,
        "reading is not acting on the task: its recovery does not start again"
    );
    assert_eq!(
        scene.state.check_actor(
            scene.fixture.devices[0].key(),
            &scene.fixture.agent_actor("coder", session),
            &mentions_read(task, waiting[0]),
        ),
        Err(PolicyViolation::AgentCannotWrite("MentionsRead")),
        "an agent cannot mark them read"
    );
}

impl Scene {
    /// Sets `[merge] mode = "origin"`.
    fn origin_mode(&mut self) {
        self.origin_mode_with("");
    }

    /// Merge mode `origin`, with `more` keys of `[merge]`.
    fn origin_mode_with(&mut self, more: &str) {
        // As the fixture's: `review = "none"`, so tasks need no review.
        let source = crate::policy::DEFAULT_POLICY_TOML
            .replace("review = \"manual\"\n", "review = \"none\"\n")
            .replace(
                "mode = \"local\"",
                &format!(
                    "mode = \"origin\"\nrepository = \"git@github.com:owner/repo.git\"\n{more}"
                ),
            );
        let fixture = &self.fixture;
        let body = fixture.policy_set(&self.state, 0, self.clock + 1, &fixture.founder, &source);
        self.apply(body);
    }

    /// A task whose work waits to merge at `commit()`.
    fn approved(&mut self) -> TaskId {
        let task = self.item(create("work"));
        let session = self.start(task);
        self.apply(moved(task, TaskState::Review));
        self.submit(session);
        task
    }
}

fn at_origin(pull_request: Option<PullRequestState>, branch_has_work: bool) -> AtOrigin {
    AtOrigin {
        pull_request,
        branch_has_work,
        merge_in_target: false,
    }
}

fn open(mergeable: Mergeable) -> Option<PullRequestState> {
    Some(PullRequestState::Open {
        mergeable,
        waits_for: OriginWait::Origin,
        auto_merge: false,
    })
}

#[test]
fn auto_merge_is_turned_on_while_the_policy_wants_it_and_the_origin_does_not_have_it() {
    let mut scene = Scene::new();
    scene.origin_mode_with("auto_merge = true");
    let task = scene.approved();
    let work = OriginWork {
        item: task,
        commit: commit(),
    };
    let after = |mergeable, auto_merge| {
        let found = at_origin(
            Some(PullRequestState::Open {
                mergeable,
                waits_for: OriginWait::Merge,
                auto_merge,
            }),
            true,
        );
        scene.state.after_pull_request(work, &found)
    };
    for mergeable in [Mergeable::Yes, Mergeable::Unknown] {
        assert_eq!(after(mergeable, false), AfterPullRequest::TurnOnAutoMerge);
        assert_eq!(after(mergeable, true), AfterPullRequest::Nothing);
    }
    assert!(matches!(
        after(Mergeable::Conflicting, false),
        AfterPullRequest::Conflicts { .. }
    ));
}

#[test]
fn only_merge_mode_origin_has_work_at_the_origin() {
    let mut scene = Scene::new();
    let task = scene.approved();
    assert!(scene.state.work_at_origin().is_empty());
    scene.origin_mode();
    let work = OriginWork {
        item: task,
        commit: commit(),
    };
    assert_eq!(scene.state.work_at_origin(), [work]);
}

#[test]
fn approved_work_is_opened_pushed_again_and_waits_while_its_pull_request_may_merge() {
    let mut scene = Scene::new();
    scene.origin_mode();
    let task = scene.approved();
    let work = OriginWork {
        item: task,
        commit: commit(),
    };
    let after = |found| scene.state.after_pull_request(work, &found);
    assert_eq!(after(at_origin(None, false)), AfterPullRequest::Open);
    assert_eq!(
        after(at_origin(open(Mergeable::Conflicting), false)),
        AfterPullRequest::Push,
        "rebased since it was pushed: the same pull request goes on"
    );
    for mergeable in [Mergeable::Yes, Mergeable::Unknown] {
        assert_eq!(
            after(at_origin(open(mergeable), true)),
            AfterPullRequest::Nothing
        );
    }
    assert_eq!(
        after(at_origin(open(Mergeable::Conflicting), true)),
        AfterPullRequest::Conflicts {
            back_to: Some(TaskState::Open)
        }
    );
    assert_eq!(
        after(at_origin(Some(PullRequestState::Closed), true)),
        AfterPullRequest::Closed
    );
}

#[test]
fn a_merge_at_the_origin_finishes_the_item_once_the_target_has_it() {
    let mut scene = Scene::new();
    scene.origin_mode();
    let task = scene.approved();
    let work = OriginWork {
        item: task,
        commit: commit(),
    };
    let merge = CommitId::Git("33221100ffeeddccbbaa99887766554433221100".parse().unwrap());
    let mut found = at_origin(Some(PullRequestState::Merged { commit: merge }), true);
    assert_eq!(
        scene.state.after_pull_request(work, &found),
        AfterPullRequest::Nothing,
        "the target has not moved there yet"
    );
    found.merge_in_target = true;
    assert_eq!(
        scene.state.after_pull_request(work, &found),
        AfterPullRequest::Merged { commit: merge }
    );

    scene.apply_by_daemon(merged(task, commit(), merge));
    assert_eq!(
        scene.state.after_pull_request(work, &found),
        AfterPullRequest::MoveToDone
    );
    scene.apply_by_daemon(moved(task, TaskState::Done));
    assert_eq!(
        scene.state.after_pull_request(work, &found),
        AfterPullRequest::Nothing
    );
    assert!(scene.state.work_at_origin().is_empty());
}

/// Sent back by a conflict, or held for the principal after the pull request was closed: only a
/// merge at the origin, by hand, still counts.
#[test]
fn work_that_no_longer_waits_to_merge_is_followed_only_for_a_merge_at_the_origin() {
    let mut scene = Scene::new();
    scene.origin_mode();
    let task = scene.approved();
    scene.apply_by_daemon(merge_claimed(task, commit()));
    scene.apply_by_daemon(moved(task, TaskState::Open));
    let work = OriginWork {
        item: task,
        commit: commit(),
    };
    assert_eq!(scene.state.work_at_origin(), [work], "by its last claim");
    for pull_request in [
        None,
        open(Mergeable::Conflicting),
        Some(PullRequestState::Closed),
    ] {
        assert_eq!(
            scene
                .state
                .after_pull_request(work, &at_origin(pull_request, true)),
            AfterPullRequest::Nothing
        );
    }
    let merge = CommitId::Git("33221100ffeeddccbbaa99887766554433221100".parse().unwrap());
    let found = AtOrigin {
        pull_request: Some(PullRequestState::Merged { commit: merge }),
        branch_has_work: true,
        merge_in_target: true,
    };
    assert_eq!(
        scene.state.after_pull_request(work, &found),
        AfterPullRequest::Merged { commit: merge }
    );

    // Closed: the blocker keeps it from waiting to merge, and from being told again.
    scene.apply_by_daemon(moved(task, TaskState::Review));
    scene.apply_by_daemon(blocker(task, "the pull request was closed"));
    assert_eq!(
        scene
            .state
            .after_pull_request(work, &at_origin(Some(PullRequestState::Closed), true)),
        AfterPullRequest::Nothing
    );
    assert_eq!(scene.state.work_at_origin(), [work]);
}

#[test]
fn a_parked_session_stays_parked_while_its_bundle_is_not_open() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    scene.apply(moved(task, TaskState::Active));
    let bundle = scene
        .apply(create_bundle("plan", BundleState::Open))
        .id()
        .into();
    scene.apply(put_in_bundle(task, Some(bundle)));
    scene.apply(bundle_moved(bundle, BundleState::Draft));
    assert_eq!(
        scene.state.turn_outcome(session, 0, 3, None),
        TurnOutcome::Continue,
        "a session that runs keeps going"
    );
    assert_eq!(
        scene.state.parked_outcome(session, 3, None),
        TurnOutcome::Park,
        "nothing wakes a parked one"
    );
    scene.apply(bundle_moved(bundle, BundleState::Open));
    assert_eq!(
        scene.state.parked_outcome(session, 3, None),
        TurnOutcome::Continue
    );
}

#[test]
fn a_session_that_continues_is_told_the_change_requests_and_what_the_conversation_has_not() {
    use crate::brief::came_back_text;
    let mut scene = Scene::new();
    let mut texts = Texts(Default::default());
    let task = scene.item(create("work"));
    let first = scene.start(task);
    scene.say(&mut texts, comment(task, "in the brief"), "in the brief");
    let told = scene.state.told_in_brief(first);
    scene.say_as_agent(&mut texts, first, comment(task, "my report"), "my report");
    scene.say_as_agent(
        &mut texts,
        first,
        edit(task, crate::event::Change::Body("My body.".into())),
        "",
    );
    scene.submit(first);
    scene.say(&mut texts, change_request(task, "use serde"), "use serde");
    scene.say(&mut texts, comment(task, "nice names"), "nice names");
    let second = scene.start(task);

    let told = scene.state.told_in_conversation(first, told);
    let untold = scene.state.untold(second, &told);
    let text = came_back_text(&scene.state, second, &untold, &texts);
    assert!(
        text.starts_with(&format!(
            "The work you submitted on task #{} came back.",
            task.short()
        )),
        "{text}"
    );
    assert_eq!(text.matches("use serde").count(), 1, "{text}");
    let (requests, since) = text.split_once("## Written for you since").unwrap();
    assert!(
        requests.contains("## Open change requests") && requests.contains(": use serde"),
        "{text}"
    );
    assert!(since.contains(": nice names"), "{text}");
    for known in ["in the brief", "my report", "My body."] {
        assert!(!text.contains(known), "the agent knows {known}: {text}");
    }
    let mut now_told = told;
    now_told.extend(untold.told());
    assert!(scene.state.untold(second, &now_told).is_empty());
}
