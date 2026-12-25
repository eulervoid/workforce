use std::collections::BTreeSet;
use std::time::Duration;

use crate::claims::{Listener, Presence};
use crate::event::{Event, EventBody, SessionEnded};
use crate::id::{SessionId, TaskId};
use crate::identity::{Actor, AgentId, DeviceKey};
use crate::item::TaskState;
use crate::lifecycle::{Interruption, SessionEnd, TurnOutcome};
use crate::name::{AgentName, ReviewStepName};
use crate::session::{CommitId, EndReason, SessionRole, Verdict};
use crate::state::{State, Trust};
use crate::testing::*;
use crate::validate::Invalid;

fn commit(byte: u8) -> CommitId {
    let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
    CommitId::Git(text.parse().unwrap())
}

fn review(commit_byte: u8, step: Option<&str>) -> SessionRole {
    SessionRole::Review {
        commit: Some(commit(commit_byte)),
        step: step.map(|name| ReviewStepName::new(name).unwrap()),
    }
}

fn every_role() -> [SessionRole; 4] {
    [
        SessionRole::Work,
        review(1, None),
        SessionRole::Supervise,
        SessionRole::Diagnose,
    ]
}

/// Two devices of `@ada`, an agent and a task.
fn with_task() -> (Fixture, State, TaskId) {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let task = fixture
        .apply(&mut state, 0, 2_001, create("work"))
        .id()
        .into();
    (fixture, state, task)
}

fn received(state: &State, events: &[&Event]) -> State {
    let mut state = state.clone();
    for event in events {
        state.receive((*event).clone(), Trust::Untrusted).unwrap();
    }
    state
}

/// Each device starts a session in `role` on the task without having seen the other's, and the
/// logs merge in either order.
fn claimed_concurrently(role: &SessionRole) -> (Fixture, State, TaskId, [Event; 2]) {
    let (fixture, state, task) = with_task();
    let start = || start_session_as("coder", task, role.clone());
    // The second device's clock is behind, so the event ids do not decide.
    let first = fixture.author(&state, 0, 3_000, start());
    let second = fixture.author(&state, 1, 2_900, start());
    let forward = received(&state, &[&first, &second]);
    let backward = received(&state, &[&second, &first]);
    assert_eq!(forward, backward);
    (fixture, forward, task, [first, second])
}

fn earlier_first(events: [Event; 2]) -> [Event; 2] {
    let [one, other] = events;
    if (one.content.hlc, one.id()) < (other.content.hlc, other.id()) {
        [one, other]
    } else {
        [other, one]
    }
}

#[test]
fn of_two_concurrent_claims_in_any_role_the_earliest_holds_and_the_other_lost() {
    for role in every_role() {
        let (fixture, state, task, events) = claimed_concurrently(&role);
        let [earlier, later] = earlier_first(events);
        let (earlier_id, later_id) = (SessionId::from(earlier.id()), SessionId::from(later.id()));
        assert_eq!(
            state.holder(task, &role).map(|session| session.id()),
            Some(earlier_id),
            "{role:?}"
        );
        assert_eq!(
            state.outclaimed(later.content.author),
            [later_id],
            "{role:?}"
        );
        assert!(
            state.outclaimed(earlier.content.author).is_empty(),
            "{role:?}"
        );
        assert!(
            state.ensure_unclaimed(task, &role).is_err(),
            "{role:?}: a third session is refused"
        );

        // Once the holder ends, the one that is left holds the claim.
        let mut state = state;
        let device = fixture
            .devices
            .iter()
            .position(|device| device.key() == earlier.content.author)
            .unwrap();
        fixture.apply(
            &mut state,
            device,
            4_000,
            end_session(earlier_id, EndReason::Released),
        );
        assert_eq!(
            state.holder(task, &role).map(|session| session.id()),
            Some(later_id),
            "{role:?}"
        );
        assert!(state.outclaimed(later.content.author).is_empty());
    }
}

#[test]
fn a_claim_in_one_role_leaves_the_others_free() {
    let (fixture, mut state, task) = with_task();
    let work: SessionId = fixture
        .apply(&mut state, 0, 3_000, start_session("coder", task))
        .id()
        .into();
    for role in every_role() {
        let holder = state.holder(task, &role).map(|session| session.id());
        let expected = (role == SessionRole::Work).then_some(work);
        assert_eq!(holder, expected, "{role:?}");
    }
}

#[test]
fn a_review_claims_its_step_of_its_commit() {
    let (fixture, mut state, task) = with_task();
    let start = |role: SessionRole| -> EventBody { start_session_as("coder", task, role) };
    let security: SessionId = fixture
        .apply(&mut state, 0, 3_000, start(review(1, Some("security"))))
        .id()
        .into();
    let held =
        |state: &State, role: SessionRole| state.holder(task, &role).map(|session| session.id());
    assert_eq!(held(&state, review(1, Some("security"))), Some(security));
    assert_eq!(held(&state, review(1, Some("style"))), None, "another step");
    assert_eq!(held(&state, review(1, None)), None, "the unnamed step");
    assert_eq!(
        held(&state, review(2, Some("security"))),
        None,
        "the same step of newer work"
    );

    // Started later on the same step, it lost; on the step of newer work, it holds.
    let late: SessionId = fixture
        .apply(&mut state, 1, 3_001, start(review(1, Some("security"))))
        .id()
        .into();
    let newer: SessionId = fixture
        .apply(&mut state, 1, 3_002, start(review(2, Some("security"))))
        .id()
        .into();
    assert_eq!(state.outclaimed(fixture.devices[1].key()), [late]);
    assert_eq!(held(&state, review(2, Some("security"))), Some(newer));
}

const MINUTE_MS: u64 = 60_000;
const LEASE: Duration = Duration::from_secs(3 * 60);

#[test]
fn a_device_is_gone_once_silent_for_longer_than_the_lease_since_the_daemon_started() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let started = 100 * MINUTE_MS;
    let never_heard = Presence::new(started, []);
    assert!(
        !never_heard.gone(device, LEASE, started + 3 * MINUTE_MS),
        "the daemon has not run for a lease yet"
    );
    assert!(never_heard.gone(device, LEASE, started + 3 * MINUTE_MS + 1));

    let heard = Presence::new(started, [(device, started + 10 * MINUTE_MS)]);
    assert!(!heard.gone(device, LEASE, started + 13 * MINUTE_MS));
    assert!(heard.gone(device, LEASE, started + 13 * MINUTE_MS + 1));

    let heard_before_the_start = Presence::new(started, [(device, started - 60 * MINUTE_MS)]);
    assert!(!heard_before_the_start.gone(device, LEASE, started + MINUTE_MS));
}

/// A daemon that listened from minute 100 to 110, looking at its clock every 10 s, and last heard
/// from `device` at 109.
fn listened_for_ten_minutes(device: DeviceKey) -> Listener {
    let mut listener = Listener::new(100 * MINUTE_MS);
    for now_ms in (100 * MINUTE_MS..=110 * MINUTE_MS).step_by(10_000) {
        listener.listen(now_ms);
        if now_ms == 109 * MINUTE_MS {
            listener.hear(device, now_ms);
        }
    }
    listener
}

/// Whether `device` is gone at each look at the clock over the lease from `from_ms`, and then just
/// after it.
fn gone_during_and_after_a_lease(
    listener: &mut Listener,
    device: DeviceKey,
    from_ms: u64,
) -> (bool, bool) {
    let until_ms = from_ms + 3 * MINUTE_MS;
    let during = (from_ms..=until_ms)
        .step_by(10_000)
        .any(|now_ms| listener.presence(now_ms).gone(device, LEASE, now_ms));
    let after = listener
        .presence(until_ms + 1)
        .gone(device, LEASE, until_ms + 1);
    (during, after)
}

#[test]
fn after_a_sleep_a_device_is_gone_only_once_the_daemon_listened_for_a_whole_lease() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let woke = 170 * MINUTE_MS;

    let mut listener = listened_for_ten_minutes(device);
    assert_eq!(
        gone_during_and_after_a_lease(&mut listener, device, woke),
        (false, true)
    );

    // An announcement of another device that is the first to arrive does not hide the sleep.
    let mut listener = listened_for_ten_minutes(device);
    listener.hear(fixture.devices[0].key(), woke);
    assert_eq!(
        gone_during_and_after_a_lease(&mut listener, device, woke),
        (false, true)
    );
}

#[test]
fn a_device_that_falls_silent_while_the_daemon_listens_is_gone_after_the_lease() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let mut listener = listened_for_ten_minutes(device);
    for now_ms in (110 * MINUTE_MS..=112 * MINUTE_MS).step_by(10_000) {
        assert!(!listener.presence(now_ms).gone(device, LEASE, now_ms));
    }
    let now_ms = 112 * MINUTE_MS + 1;
    assert!(listener.presence(now_ms).gone(device, LEASE, now_ms));
}

#[test]
fn a_clock_set_back_does_not_keep_a_silent_device_there_for_longer_than_a_lease() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let mut listener = listened_for_ten_minutes(device);
    assert_eq!(
        gone_during_and_after_a_lease(&mut listener, device, 50 * MINUTE_MS),
        (false, true)
    );
}

#[test]
fn after_a_sleep_a_device_counts_as_heard_once_it_is_heard_again() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let mut listener = listened_for_ten_minutes(device);
    assert!(listener.presence(110 * MINUTE_MS).heard(device));
    let woke = 170 * MINUTE_MS;
    assert!(
        !listener.presence(woke).heard(device),
        "a claim it wrote during the sleep may not have arrived"
    );
    listener.hear(device, woke + 1_000);
    assert!(listener.presence(woke + 1_000).heard(device));
}

#[test]
fn a_sleep_breaks_off_the_listening_once_and_a_short_pause_does_not() {
    let (fixture, _, _) = with_task();
    let mut listener = listened_for_ten_minutes(fixture.devices[1].key());
    assert_eq!(listener.breaks(110 * MINUTE_MS + 30_000), 0);
    let woke = 170 * MINUTE_MS;
    // Whatever notes first that the daemon listens again.
    listener.hear(fixture.devices[1].key(), woke);
    assert_eq!(listener.breaks(woke), 1);
    assert_eq!(listener.breaks(woke + 10_000), 1);
    assert_eq!(listener.breaks(50 * MINUTE_MS), 2, "the clock was set back");
}

#[test]
fn a_daemon_that_wakes_takes_over_a_session_only_after_a_lease() {
    let (fixture, mut state, task) = with_task();
    let (asking, other) = (fixture.devices[0].key(), fixture.devices[1].key());
    let session: SessionId = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    let mut listener = listened_for_ten_minutes(other);
    let woke = 170 * MINUTE_MS;
    for now_ms in (woke..=woke + 3 * MINUTE_MS).step_by(10_000) {
        let presence = listener.presence(now_ms);
        assert!(state.expired(asking, &presence, now_ms).is_empty());
        assert!(
            state
                .claimable(task, &SessionRole::Work, asking, &presence, now_ms)
                .is_err()
        );
    }
    let now_ms = woke + 3 * MINUTE_MS + 1;
    let presence = listener.presence(now_ms);
    assert_eq!(
        state.claimable(task, &SessionRole::Work, asking, &presence, now_ms),
        Ok(vec![session])
    );
}

#[test]
fn a_daemon_takes_over_the_claim_of_a_gone_device_of_its_principal() {
    let (fixture, mut state, task) = with_task();
    let (asking, other) = (fixture.devices[0].key(), fixture.devices[1].key());
    let gone: SessionId = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    let started = 10 * MINUTE_MS;
    let silent = Presence::new(started, []);
    let later = started + 4 * MINUTE_MS;
    let claimable = |state: &State, device, presence: &Presence, now_ms| {
        state.claimable(task, &SessionRole::Work, device, presence, now_ms)
    };
    assert_eq!(claimable(&state, asking, &silent, later), Ok(vec![gone]));
    assert!(
        claimable(&state, asking, &silent, started + MINUTE_MS).is_err(),
        "the daemon has not run for a lease"
    );
    let heard = Presence::new(started, [(other, later - MINUTE_MS)]);
    assert!(claimable(&state, asking, &heard, later).is_err());
    assert!(
        claimable(&state, other, &silent, later).is_err(),
        "a device does not take over its own session"
    );
    // Without presence, what only a session on another device of the principal holds may yet be
    // taken over; one on the asking device may not.
    assert_eq!(
        state.ensure_takeable(task, &SessionRole::Work, asking),
        Ok(())
    );
    assert!(
        state
            .ensure_takeable(task, &SessionRole::Work, other)
            .is_err()
    );
    assert_eq!(
        state.claimable(task, &SessionRole::Supervise, asking, &heard, later),
        Ok(vec![]),
        "nothing claims the role"
    );

    // A longer lease in the policy keeps the claim.
    let source = format!(
        "{}\n[claims]\nlease = \"5m\"\n",
        crate::policy::DEFAULT_POLICY_TOML
    );
    let body = fixture.policy_set(&state, 0, 4_000, &fixture.founder, &source);
    fixture.apply(&mut state, 0, 4_000, body);
    assert!(claimable(&state, asking, &silent, later).is_err());
    assert_eq!(
        claimable(&state, asking, &silent, started + 6 * MINUTE_MS),
        Ok(vec![gone])
    );
}

#[test]
fn a_claim_of_another_principal_is_not_taken_over() {
    let (fixture, mut state, task) = with_task();
    let member = Actor::Principal(fixture.member.key());
    for body in [define_agent("helper"), start_session("helper", task)] {
        let event = state
            .builder(fixture.member_device.key(), member.clone(), 3_000)
            .unwrap()
            .sign(&fixture.member_device, body)
            .unwrap();
        state.receive(event, Trust::Untrusted).unwrap();
    }
    let silent = Presence::new(0, []);
    let claim = state
        .claimable(
            task,
            &SessionRole::Work,
            fixture.devices[0].key(),
            &silent,
            60 * MINUTE_MS,
        )
        .unwrap_err();
    assert_eq!(claim.item, task);
    assert!(
        state
            .ensure_takeable(task, &SessionRole::Work, fixture.devices[0].key())
            .is_err()
    );
}

#[test]
fn only_a_daemon_of_the_principal_ends_a_session_of_another_device_and_only_as_lease_expired() {
    let (fixture, mut state, task) = with_task();
    let session: SessionId = fixture
        .apply(&mut state, 0, 3_000, start_session("coder", task))
        .id()
        .into();
    let daemon = Actor::Daemon(fixture.founder.key());
    let refused = |actor: Actor, reason| {
        let event = fixture.author_as(&state, 1, actor, 4_000, end_session(session, reason));
        state.clone().receive(event, Trust::Untrusted).map(|_| ())
    };
    assert_eq!(
        refused(daemon.clone(), EndReason::Cancelled),
        Err(Invalid::EndsSessionOfAnotherDevice(session))
    );
    assert_eq!(
        refused(fixture.founder_actor(), EndReason::LeaseExpired),
        Err(Invalid::EndsSessionOfAnotherDevice(session)),
        "the principal stops a session through the daemon of its device"
    );
    let member = Actor::Daemon(fixture.member.key());
    let by_member = state
        .builder(fixture.member_device.key(), member, 4_000)
        .unwrap()
        .sign(
            &fixture.member_device,
            end_session(session, EndReason::LeaseExpired),
        )
        .unwrap();
    assert_eq!(
        state
            .clone()
            .receive(by_member, Trust::Untrusted)
            .map(|_| ()),
        Err(Invalid::EndsSessionOfAnotherDevice(session)),
        "a daemon of another principal"
    );

    assert_eq!(refused(daemon, EndReason::LeaseExpired), Ok(()));
    fixture.apply(
        &mut state,
        0,
        4_001,
        end_session(session, EndReason::Cancelled),
    );
}

#[test]
fn the_closing_of_a_takeover_is_accepted_from_the_device_taking_over() {
    let (fixture, mut state, task) = with_task();
    let session: SessionId = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    let closing = state
        .closing(
            session,
            &SessionEnd::Interruption(Interruption::LeaseExpired),
            Some(commit(1)),
        )
        .unwrap();
    assert_eq!(closing.note, None, "a takeover writes no comment on why");
    let body = EventBody::SessionEnded(SessionEnded {
        session,
        reason: closing.reason,
        because: None,
        head: closing.head,
    });
    let event = fixture.author_as(&state, 0, closing.actor, 4_000, body);
    state.receive(event, Trust::Untrusted).unwrap();
    assert_eq!(
        state.session(session).unwrap().ended().unwrap().reason,
        EndReason::LeaseExpired
    );
}

/// The device of `@ada` that ran a session went away; the other took the session over and started
/// its own, while the first, back but not yet in sync, ended the session itself.
#[test]
fn a_takeover_and_a_late_end_from_the_returning_device_converge() {
    let (fixture, base, task) = with_task();
    let returning = fixture.devices[1].key();
    let started = fixture.author(&base, 1, 3_000, start_session("coder", task));
    let gone: SessionId = started.id().into();
    let base = received(&base, &[&started]);

    let silent = Presence::new(10 * MINUTE_MS, []);
    let now = 20 * MINUTE_MS;
    let mut taking_over = base.clone();
    let ended = taking_over
        .claimable(
            task,
            &SessionRole::Work,
            fixture.devices[0].key(),
            &silent,
            now,
        )
        .unwrap();
    assert_eq!(ended, [gone]);
    let daemon = Actor::Daemon(fixture.founder.key());
    let expired = fixture.author_as(
        &taking_over,
        0,
        daemon.clone(),
        now,
        end_session(gone, EndReason::LeaseExpired),
    );
    taking_over = received(&taking_over, &[&expired]);
    let takeover = fixture.author(&taking_over, 0, now + 1, start_session("coder", task));
    let successor: SessionId = takeover.id().into();

    let late = fixture.author_as(
        &base,
        1,
        daemon,
        now + 2,
        end_session(gone, EndReason::Interrupted),
    );
    let forward = received(&base, &[&expired, &takeover, &late]);
    let backward = received(&base, &[&late, &expired, &takeover]);
    assert_eq!(forward, backward);
    let ended = forward.session(gone).unwrap().ended().unwrap();
    assert_eq!(
        ended.reason,
        EndReason::LeaseExpired,
        "the earliest end counts"
    );
    assert_eq!(
        forward
            .holder(task, &SessionRole::Work)
            .map(|session| session.id()),
        Some(successor)
    );
    assert!(forward.outclaimed(returning).is_empty());
    let hears_the_other = Presence::new(10 * MINUTE_MS, [(fixture.devices[0].key(), now)]);
    assert!(
        forward
            .claimable(task, &SessionRole::Work, returning, &hears_the_other, now)
            .is_err(),
        "the device that came back finds the claim held"
    );
}

/// A session that lost its claim names the one that has it: the holder for an `Outclaimed` end,
/// the takeover for a `LeaseExpired` one. Other ends name none.
#[test]
fn a_session_that_lost_its_claim_names_the_session_that_has_it() {
    let (fixture, state, task, events) = claimed_concurrently(&SessionRole::Work);
    let [earlier, later] = earlier_first(events);
    let (holder, lost) = (SessionId::from(earlier.id()), SessionId::from(later.id()));
    let device = |event: &Event| {
        fixture
            .devices
            .iter()
            .position(|device| device.key() == event.content.author)
            .unwrap()
    };
    let taken_over_by = |state: &State, session: SessionId| {
        state
            .taken_over_by(state.session(session).unwrap())
            .map(|session| session.id())
    };
    let mut state = state;
    assert_eq!(taken_over_by(&state, lost), None, "live");
    fixture.apply(
        &mut state,
        device(&later),
        5_000,
        end_session(lost, EndReason::Outclaimed),
    );
    assert_eq!(taken_over_by(&state, lost), Some(holder));

    // The holder's device is gone, and the other takes over.
    let taking_over = 1 - device(&earlier);
    let daemon = Actor::Daemon(fixture.founder.key());
    let expired = fixture.author_as(
        &state,
        taking_over,
        daemon,
        6_000,
        end_session(holder, EndReason::LeaseExpired),
    );
    let mut state = received(&state, &[&expired]);
    assert_eq!(
        taken_over_by(&state, holder),
        None,
        "the takeover has not arrived"
    );
    let takeover: SessionId = fixture
        .apply(&mut state, taking_over, 6_001, start_session("coder", task))
        .id()
        .into();
    assert_eq!(taken_over_by(&state, holder), Some(takeover));
    assert_eq!(taken_over_by(&state, lost), Some(holder), "unchanged");

    fixture.apply(
        &mut state,
        taking_over,
        7_000,
        end_session(takeover, EndReason::Released),
    );
    fixture.apply(&mut state, taking_over, 7_001, start_session("coder", task));
    assert_eq!(taken_over_by(&state, takeover), None, "released");
}

/// The active item of a gone device's work session is offered to the dispatcher of another
/// device of the principal, to take over; while the device is there, it is not.
#[test]
fn the_dispatcher_is_offered_the_work_of_a_gone_device() {
    let (fixture, mut state, task) = with_task();
    let asking = fixture.devices[0].key();
    let gone: SessionId = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    fixture.apply(&mut state, 1, 3_001, moved(task, TaskState::Active));
    let coder = AgentId {
        principal: fixture.founder.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let started = 10 * MINUTE_MS;
    let later = started + 4 * MINUTE_MS;
    let offered = |expired: &BTreeSet<SessionId>| -> Vec<TaskId> {
        state
            .dispatchable(asking, &coder, expired)
            .iter()
            .map(|item| item.id())
            .collect()
    };

    let heard = Presence::new(started, [(fixture.devices[1].key(), later)]);
    let present = state.expired(asking, &heard, later);
    assert!(present.is_empty());
    assert!(offered(&present).is_empty());
    assert!(state.held(task, &SessionRole::Work, &present));

    let expired = state.expired(asking, &Presence::new(started, []), later);
    assert_eq!(expired, BTreeSet::from([gone]));
    assert_eq!(offered(&expired), [task]);
    assert!(!state.held(task, &SessionRole::Work, &expired));
    assert!(
        state
            .expired(fixture.devices[1].key(), &Presence::new(started, []), later)
            .is_empty(),
        "a device's own sessions never expire for it"
    );
}

/// The device of a work session that was taken over comes back and names the session's last
/// head in a comment as its agent; every device then knows the commits.
#[test]
fn a_returning_device_names_the_last_head_of_its_session_that_was_taken_over() {
    let (fixture, mut state, task) = with_task();
    let returning = fixture.devices[1].key();
    let gone: SessionId = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    let daemon = Actor::Daemon(fixture.founder.key());
    let expired = fixture.author_as(
        &state,
        0,
        daemon,
        4_000,
        end_session(gone, EndReason::LeaseExpired),
    );
    state.receive(expired, Trust::Untrusted).unwrap();

    let agent = fixture.agent_actor("coder", gone);
    let named = EventBody::Commented(crate::event::Commented {
        head: Some(commit(7)),
        ..crate::event::Commented::plain(task.into(), "the last commit of the session")
    });
    assert_eq!(state.check_actor(returning, &agent, &named), Ok(()));
    let plain = comment(task, "anything else");
    assert!(
        state.check_actor(returning, &agent, &plain).is_err(),
        "an ended session writes nothing else"
    );
    assert!(
        state
            .check_actor(fixture.devices[0].key(), &agent, &named)
            .is_err(),
        "only the session's own device names its head"
    );
    let event = fixture.author_as(&state, 1, agent, 5_000, named.clone());
    state.receive(event, Trust::Untrusted).unwrap();
    assert_eq!(state.session(gone).unwrap().head(), Some(commit(7)));

    // A session its own device ended had its head named at the end.
    let released: SessionId = fixture
        .apply(&mut state, 1, 6_000, start_session("coder", task))
        .id()
        .into();
    fixture.apply(
        &mut state,
        1,
        7_000,
        end_session(released, EndReason::Released),
    );
    let agent = fixture.agent_actor("coder", released);
    assert!(
        state.check_actor(returning, &agent, &named).is_err(),
        "only a session that was taken over names its head after its end"
    );
}

/// What two devices of `@ada` wrote apart from each other, from the state both had.
struct Apart {
    fixture: Fixture,
    before: State,
    /// Of device 0, which was there all the time, and of device 1, which comes back.
    there: Vec<Event>,
    returning: Vec<Event>,
}

impl Apart {
    fn new(fixture: Fixture, before: State) -> Self {
        Self {
            fixture,
            before,
            there: Vec::new(),
            returning: Vec::new(),
        }
    }

    /// Device `device` writes `bodies` one after the other, the first at `at_ms`, each made with the
    /// id of the one before.
    fn write(
        &mut self,
        device: usize,
        at_ms: u64,
        bodies: &[&dyn Fn(Option<SessionId>) -> EventBody],
    ) -> SessionId {
        let written = match device {
            0 => &mut self.there,
            _ => &mut self.returning,
        };
        let mut state = received(&self.before, &written.iter().collect::<Vec<_>>());
        let mut first = None;
        for (index, body) in bodies.iter().enumerate() {
            let now_ms = at_ms + u64::try_from(index).unwrap();
            let daemon = Actor::Daemon(self.fixture.founder.key());
            let event = self
                .fixture
                .author_as(&state, device, daemon, now_ms, body(first));
            state.receive(event.clone(), Trust::Untrusted).unwrap();
            first.get_or_insert(SessionId::from(event.id()));
            written.push(event);
        }
        first.expect("something is written")
    }

    /// A work session on `task` that starts on `device` at `at_ms` and submits `commit`.
    fn submits(&mut self, device: usize, at_ms: u64, task: TaskId, commit: CommitId) -> SessionId {
        self.write(
            device,
            at_ms,
            &[
                &|_| start_session("coder", task),
                &|session| moved_by(task, TaskState::Active, session.unwrap()),
                &|session| moved_by(task, TaskState::Review, session.unwrap()),
                &|session| submit_session(session.unwrap(), commit),
            ],
        )
    }

    /// Device 0 takes `session` over at `at_ms`, as when its device was gone for the lease.
    fn takes_over(&mut self, at_ms: u64, task: TaskId, session: SessionId) {
        self.write(
            0,
            at_ms,
            &[&|_| moved_by(task, TaskState::Open, session), &|_| {
                end_session(session, EndReason::LeaseExpired)
            }],
        );
    }

    /// The state on every device once all of it arrived, which is the same in either order and
    /// with the two logs mixed.
    fn synced(&self) -> State {
        let there: Vec<&Event> = self.there.iter().collect();
        let returning: Vec<&Event> = self.returning.iter().collect();
        let merged = received(&received(&self.before, &there), &returning);
        assert_eq!(
            received(&received(&self.before, &returning), &there),
            merged
        );
        let mut mixed: Vec<&Event> = there.into_iter().chain(returning).collect();
        mixed.sort_by_key(|event| (event.content.hlc, event.id()));
        assert_eq!(received(&self.before, &mixed), merged);
        merged
    }
}

/// A task whose session runs on device 1, which both devices know of.
fn with_a_session_on_the_returning_device() -> (Apart, TaskId, SessionId) {
    let (fixture, mut state, task) = with_task();
    let session = fixture
        .apply(&mut state, 1, 3_000, start_session("coder", task))
        .id()
        .into();
    fixture.apply(
        &mut state,
        1,
        3_001,
        moved_by(task, TaskState::Active, session),
    );
    (Apart::new(fixture, state), task, session)
}

#[test]
fn a_merged_task_stays_done_whatever_a_device_that_had_not_heard_of_it_writes() {
    let (mut apart, task, old) = with_a_session_on_the_returning_device();
    apart.takes_over(4_000, task, old);
    apart.submits(0, 4_010, task, commit(1));
    apart.write(
        0,
        4_020,
        &[&|_| merged(task, commit(1), commit(2)), &|_| {
            moved(task, TaskState::Done)
        }],
    );
    // It resumes its session, which gives the task back, and starts another, which submits.
    apart.write(
        1,
        5_000,
        &[&|_| moved_by(task, TaskState::Open, old), &|_| {
            end_session(old, EndReason::Released)
        }],
    );
    apart.submits(1, 5_010, task, commit(3));
    let state = apart.synced();
    assert_eq!(state.live_state(task), Some(TaskState::Done));
    assert_eq!(
        state.session(old).unwrap().ended().unwrap().reason,
        EndReason::LeaseExpired
    );
}

#[test]
fn a_cancelled_task_stays_cancelled_when_a_device_that_had_not_heard_of_it_starts_a_session() {
    let (fixture, state, task) = with_task();
    let mut apart = Apart::new(fixture, state);
    apart.write(0, 4_000, &[&|_| moved(task, TaskState::Cancelled)]);
    let late = apart.write(
        1,
        5_000,
        &[&|_| start_session("coder", task), &|session| {
            moved_by(task, TaskState::Active, session.unwrap())
        }],
    );
    let mut state = apart.synced();
    assert_eq!(state.live_state(task), Some(TaskState::Cancelled));
    assert_eq!(
        state.turn_outcome(late, 0, 3, None),
        TurnOutcome::Close,
        "the session that started stops"
    );

    // Opened again, it can be worked on.
    let fixture = &apart.fixture;
    fixture.apply(&mut state, 0, 6_000, moved(task, TaskState::Open));
    assert_eq!(state.live_state(task), Some(TaskState::Open));
    fixture.apply(
        &mut state,
        1,
        6_001,
        moved_by(task, TaskState::Active, late),
    );
    assert_eq!(state.live_state(task), Some(TaskState::Active));
}

#[test]
fn a_submission_stays_in_review_whatever_a_session_that_was_taken_over_writes() {
    let (mut apart, task, old) = with_a_session_on_the_returning_device();
    apart.takes_over(4_000, task, old);
    apart.submits(0, 4_010, task, commit(1));
    let mut releasing = Apart::new(apart.fixture, apart.before.clone());
    releasing.there.clone_from(&apart.there);
    releasing.write(
        1,
        5_000,
        &[&|_| moved_by(task, TaskState::Open, old), &|_| {
            end_session(old, EndReason::Released)
        }],
    );
    let state = releasing.synced();
    assert_eq!(state.live_state(task), Some(TaskState::Review));

    let mut submitting = Apart::new(releasing.fixture, apart.before);
    submitting.there = apart.there;
    submitting.write(
        1,
        5_000,
        &[&|_| moved_by(task, TaskState::Review, old), &|_| {
            submit_session(old, commit(3))
        }],
    );
    let state = submitting.synced();
    assert_eq!(state.live_state(task), Some(TaskState::Review));
    assert_eq!(state.submission(task).unwrap().0, Some(commit(1)));
    assert_eq!(
        state.work_head(task),
        Some(commit(1)),
        "the next session goes on from the work of the one that took over"
    );
}

#[test]
fn a_verdict_of_a_review_session_that_was_taken_over_does_not_send_the_work_back() {
    let (fixture, mut state, _) = with_task();
    fixture.apply(&mut state, 0, 2_002, define_agent("critic"));
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_003, create_reviewed("work", "light"))
        .id()
        .into();
    let worked = fixture
        .apply(&mut state, 0, 2_004, start_session("coder", task))
        .id();
    fixture.apply(&mut state, 0, 2_005, moved(task, TaskState::Review));
    fixture.apply(
        &mut state,
        0,
        2_006,
        submit_session(worked.into(), commit(1)),
    );
    let reviewing: SessionId = fixture
        .apply(
            &mut state,
            1,
            3_000,
            start_review("critic", task, commit(1)),
        )
        .id()
        .into();
    let status = state.review_status(task);

    let returning = fixture.author_as(
        &state,
        1,
        fixture.agent_actor("critic", reviewing),
        5_000,
        verdict(task, commit(1), Verdict::RequestChanges),
    );
    let mut apart = Apart::new(fixture, state);
    apart.returning.push(returning);
    apart.write(
        0,
        4_000,
        &[&|_| end_session(reviewing, EndReason::LeaseExpired)],
    );
    let state = apart.synced();
    assert_eq!(state.live_state(task), Some(TaskState::Review));
    assert_eq!(state.review_status(task), status, "its step is still open");
}

#[test]
fn a_device_counts_as_heard_when_an_event_it_wrote_lately_arrives() {
    let (fixture, _, _) = with_task();
    let device = fixture.devices[1].key();
    let now_ms = 113 * MINUTE_MS;
    let after = |wrote_ms| {
        let mut listener = listened_for_ten_minutes(device);
        for now_ms in (110 * MINUTE_MS..=now_ms).step_by(10_000) {
            listener.listen(now_ms);
        }
        listener.hear_of(device, wrote_ms, now_ms);
        listener.presence(now_ms)
    };
    assert!(!after(now_ms - 1_000).gone(device, LEASE, now_ms));
    assert!(
        after(100 * MINUTE_MS).gone(device, LEASE, now_ms),
        "an old event says nothing of now"
    );
    assert!(
        after(now_ms + 30 * MINUTE_MS).gone(device, LEASE, now_ms + 3 * MINUTE_MS + 1),
        "a clock that is ahead does not keep a device there for longer than a lease"
    );
}
