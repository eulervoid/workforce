//! The removal of a device, and what is void because of it (SPEC §5 and §6).

use crate::claims::Presence;
use crate::event::{Change, Event, EventBody, HoldLifted, InviteCreated, InviteKind};
use crate::hold::HoldScope;
use crate::id::{CommentId, EventId, ItemId, SessionId, TaskId};
use crate::identity::{Actor, DeviceKey, DeviceSigner, InviteSigner, PrincipalSigner, Signed};
use crate::invite::JoinRefusal;
use crate::item::{TaskEntry, TaskState};
use crate::removal::SignedRemoval;
use crate::session::{CommitId, EndReason, SessionRole};
use crate::state::{Disposition, State, Trust};
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

/// A replica: a state and the log it was folded from, folded again when it has to be.
#[derive(Clone)]
pub(super) struct Peer {
    pub(super) state: State,
    pub(super) log: Vec<Event>,
}

impl Peer {
    /// Before the genesis.
    pub(super) fn empty() -> Self {
        Self {
            state: State::new(),
            log: Vec::new(),
        }
    }

    pub(super) fn new(fixture: &Fixture) -> Self {
        Self {
            state: fixture.state(),
            log: vec![fixture.genesis.clone()],
        }
    }

    pub(super) fn receive(&mut self, event: &Event) -> Result<Disposition, Invalid> {
        let received = self.state.receive(event.clone(), Trust::Untrusted)?;
        assert!(received.rejected.is_empty());
        self.log.extend(received.applied);
        if self.state.is_outdated() {
            self.state.refold(&self.log);
        }
        Ok(received.disposition)
    }

    pub(super) fn applies(&mut self, event: &Event) {
        assert_eq!(self.receive(event), Ok(Disposition::Applied));
    }

    /// Takes in whatever `other` has.
    pub(super) fn sync(&mut self, other: &Peer) {
        for event in &other.log {
            self.receive(event).unwrap();
        }
    }

    /// Writes the next event of `device` for `principal` and applies it.
    pub(super) fn write(
        &mut self,
        device: &DeviceSigner,
        principal: &PrincipalSigner,
        now_ms: u64,
        body: EventBody,
    ) -> Event {
        self.write_as(device, Actor::Principal(principal.key()), now_ms, body)
    }

    pub(super) fn write_as(
        &mut self,
        device: &DeviceSigner,
        actor: Actor,
        now_ms: u64,
        body: EventBody,
    ) -> Event {
        let builder = self.state.builder(device.key(), actor, now_ms).unwrap();
        let event = builder.sign(device, body).unwrap();
        self.applies(&event);
        event
    }

    pub(super) fn titles(&self) -> Vec<&str> {
        let mut titles: Vec<&str> = self.state.live_tasks().map(|task| task.title()).collect();
        titles.sort();
        titles
    }

    pub(super) fn void(&self, device: DeviceKey) -> Vec<EventId> {
        self.state
            .void_events()
            .filter(|(author, _)| *author == device)
            .flat_map(|(_, events)| events.iter().copied())
            .collect()
    }
}

pub(super) fn device(seed: u8) -> DeviceSigner {
    DeviceSigner::from_bytes(&[seed; 32]).unwrap()
}

pub(super) fn sorted(events: &[&Event]) -> Vec<EventId> {
    let mut ids: Vec<EventId> = events.iter().map(|event| event.id()).collect();
    ids.sort();
    ids
}

#[test]
fn only_what_the_removal_had_seen_counts_whatever_the_clock_says() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let mut here = Peer::new(&fixture);
    let mut there = Peer::new(&fixture);
    let seen = there.write(lost, &fixture.founder, 2_000, create("seen"));
    here.sync(&there);
    // Written with a clock behind that of the removal, which never saw it.
    let backdated = there.write(lost, &fixture.founder, 2_001, create("backdated"));
    let later = there.write(
        lost,
        &fixture.founder,
        9_000,
        edit(seen.id().into(), Change::Title("renamed".into())),
    );
    let removal = here.write(
        keeper,
        &fixture.founder,
        5_000,
        fixture.remove_device(0, lost.key()),
    );

    // One learns of the removal first, the other of what is void.
    let before = here.clone();
    here.sync(&there);
    there.sync(&before);
    assert_eq!(here.state, there.state);
    assert_eq!(here.titles(), ["seen"]);
    assert_eq!(here.void(lost.key()), sorted(&[&backdated, &later]));
    let by = here.state.removal_of(lost.key()).unwrap();
    assert_eq!(
        (by.by(), by.signed.written_by(), by.stamp.id, by.stamp.hlc),
        (
            fixture.founder.key(),
            keeper.key(),
            removal.id(),
            removal.content.hlc
        )
    );
    assert_eq!(here.state.removals(), [by]);
    assert!(here.state.removal_of(keeper.key()).is_none());
    let founder = here.state.member(&fixture.founder.key()).unwrap();
    assert_eq!(founder.devices, [keeper.key()].into());
    let removed: Vec<_> = (here.state.devices())
        .filter(|info| info.removed.is_some())
        .map(|info| info.device)
        .collect();
    assert_eq!(removed, [lost.key()]);
    // Its creation, and not the edit of its title.
    let activity = (here.state).activity(ItemId::from(seen.id()), &here.log);
    assert_eq!(activity.len(), 1);
}

#[test]
fn the_state_is_folded_again_only_when_something_folded_becomes_void() {
    let fixture = Fixture::new(3);
    let mut state = fixture.state();
    fixture.apply(&mut state, 1, 2_000, create("seen"));
    let unseen = state.clone();
    let removal = |state: &State, device: usize| {
        let body = fixture.remove_device(0, fixture.devices[device].key());
        fixture.author(state, 0, 3_000, body)
    };
    state.receive(removal(&state, 1), Trust::Untrusted).unwrap();
    assert!(!state.is_outdated());
    // What arrives after the removal is void at once.
    let void = fixture.author(&unseen, 1, 2_500, create("void"));
    state.receive(void, Trust::Untrusted).unwrap();
    assert!(!state.is_outdated());
    assert_eq!(state.tasks().count(), 1);

    let late = removal(&state, 2);
    fixture.apply(&mut state, 2, 3_500, create("folded already"));
    state.receive(late, Trust::Untrusted).unwrap();
    assert!(state.is_outdated());
}

#[test]
fn who_may_remove_whose_device() {
    let fixture = Fixture::new(2);
    let mut peer = Peer::new(&fixture);
    let workforce = fixture.workforce();
    let [first, second] = &fixture.devices[..] else {
        unreachable!()
    };
    let (founder, member, phone) = (&fixture.founder, &fixture.member, &fixture.member_device);
    let refused = |peer: &Peer, device: &DeviceSigner, actor: &PrincipalSigner, body: EventBody| {
        let authoring = peer.state.check_policy(&body);
        let event = (peer.state)
            .builder(device.key(), Actor::Principal(actor.key()), 2_000)
            .unwrap()
            .sign(device, body)
            .unwrap();
        (
            authoring,
            peer.clone().receive(&event).expect_err("it is refused"),
        )
    };

    let itself = removal(founder, workforce, first.key(), first.key());
    assert_eq!(
        refused(&peer, first, founder, itself),
        (Err(PolicyViolation::RemovesItself), Invalid::RemovesItself)
    );
    let of_another = removal(member, workforce, phone.key(), first.key());
    assert_eq!(
        refused(&peer, phone, member, of_another),
        (
            Err(PolicyViolation::RemovesDeviceOfAnotherMember(first.key())),
            Invalid::RemovesDeviceOfAnotherMember(first.key())
        )
    );
    let stranger = device(90).key();
    let of_nobody = removal(founder, workforce, first.key(), stranger);
    assert_eq!(
        refused(&peer, first, founder, of_nobody),
        (
            Err(PolicyViolation::UnknownDevice(stranger)),
            Invalid::UnknownDevice(stranger)
        )
    );
    // A statement signed for one device to write cannot be written by another.
    let copied = removal(founder, workforce, first.key(), phone.key());
    assert_eq!(
        refused(&peer, second, founder, copied).1,
        Invalid::SignedForAnotherDevice
    );
    // The signature of the founder does not make it an act of a member.
    let borrowed = removal(founder, workforce, phone.key(), first.key());
    assert_eq!(
        refused(&peer, phone, member, borrowed).1,
        Invalid::ActorMismatch
    );
    let forged = removal(member, workforce, first.key(), phone.key());
    assert_eq!(
        refused(&peer, first, founder, forged).1,
        Invalid::ActorMismatch
    );

    // The founder removes the device of a member, once.
    let body = fixture.remove_device(0, phone.key());
    assert_eq!(peer.state.check_policy(&body), Ok(()));
    peer.write(first, founder, 3_000, body.clone());
    assert_eq!(
        peer.state.check_policy(&body),
        Err(PolicyViolation::AlreadyRemoved(phone.key()))
    );
}

#[test]
fn an_agent_removes_no_device() {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let task = fixture.apply(&mut state, 0, 2_001, create("work"));
    let started = fixture.apply(
        &mut state,
        0,
        2_002,
        start_session("coder", task.id().into()),
    );
    let agent = fixture.agent_actor("coder", started.id().into());
    let body = fixture.remove_device(0, fixture.devices[1].key());
    assert_eq!(
        state.check_actor(fixture.devices[0].key(), &agent, &body),
        Err(PolicyViolation::AgentCannotWrite("DeviceRemoved"))
    );
}

#[test]
fn what_others_wrote_on_void_items_is_admitted_and_nothing_of_it_shows() {
    let fixture = Fixture::new(3);
    let [keeper, lost, spare] = &fixture.devices[..] else {
        unreachable!()
    };
    let (founder, member, phone) = (&fixture.founder, &fixture.member, &fixture.member_device);
    let mut here = Peer::new(&fixture);
    let kept = here.write(keeper, founder, 2_000, create("kept"));
    let kept_task = TaskId::from(kept.id());
    let mut there = here.clone();
    let body = fixture.remove_device(0, lost.key());
    here.write(keeper, founder, 3_000, body);

    // The lost device, a member and another device of the principal go on without knowing.
    let mut lost_writes = |now_ms, body| there.write(lost, founder, now_ms, body).id();
    let void_task = TaskId::from(lost_writes(3_100, create("void")));
    let void_bundle = lost_writes(3_101, create_bundle("void", BundleState::Open)).into();
    let void_comment = CommentId::from(lost_writes(3_102, blocker(kept_task, "void")));
    lost_writes(3_103, define_agent("helper"));
    let void_session = SessionId::from(lost_writes(3_104, start_session("helper", kept_task)));
    let void_hold = lost_writes(3_105, place_hold(HoldScope::Workforce));
    let on_void = [
        comment(void_task, "on a void task"),
        resolving(kept_task, "answers a void blocker", &[void_comment]),
        mentions_read(kept_task, void_comment),
        draft_read(void_task),
        depends_on(kept_task, void_task),
        depends_on(void_task, kept_task),
        put_in_bundle(kept_task, Some(void_bundle)),
        moved(void_task, TaskState::Done),
        archive(void_task),
        EventBody::HoldLifted(HoldLifted { hold: void_hold }),
        create("written after all that"),
    ];
    for (now_ms, body) in (3_200..).zip(on_void) {
        there.write(phone, member, now_ms, body);
    }
    let on_void_session = [
        end_session(void_session, EndReason::LeaseExpired),
        count_usage(void_session, usage(1, 1)),
        // An agent that only the lost device defined.
        start_session("helper", void_task),
    ];
    for (now_ms, body) in (3_300..).zip(on_void_session) {
        there.write_as(spare, Actor::Daemon(founder.key()), now_ms, body);
    }

    let before = here.clone();
    here.sync(&there);
    there.sync(&before);
    assert_eq!(here.state, there.state);
    assert_eq!(here.log.len(), there.log.len());
    assert_eq!(here.titles(), ["kept", "written after all that"]);
    let state = &here.state;
    let task = state.task_including_archived(kept_task).unwrap();
    let graph = state.dependency_graph();
    assert_eq!(state.unfinished_dependencies(&graph, kept_task), []);
    assert_eq!(state.ensure_unblocked(kept_task), Ok(()));
    assert_eq!(
        (task.depends_on().values().count(), task.bundle()),
        (0, None)
    );
    assert_eq!(state.bundles().count(), 0);
    assert!(state.session(void_session).is_none());
    assert!(state.holds().is_empty());
    assert_eq!(state.agents().count(), 0);
    assert_eq!(state.item(void_task.into()), None);
    // The session that `spare` started is there, though its task is not.
    assert_eq!(state.live_sessions().count(), 1);

    // Work can still be written on what is there, not on what is void.
    assert_eq!(
        state.check_policy(&comment(void_task, "more")),
        Err(PolicyViolation::UnknownItem(void_task.into()))
    );
}

#[test]
fn an_invite_of_a_removed_device_binds_nobody_who_joins_after_the_removal() {
    let fixture = Fixture::new(2);
    let [lost, keeper] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut there = Peer::new(&fixture);
    // `lost` is device 0, which the fixture invites with.
    let (used, used_secret) = fixture.invite(&there.state, 2_000, 99_000);
    there.applies(&used);
    let (prepared, prepared_secret) = fixture.invite(&there.state, 2_001, 99_000);
    there.applies(&prepared);
    let (membership, member_secret) = fixture.member_invite(&there.state, "mallory", 2_002, 99_000);
    there.applies(&membership);
    let (desktop, prepared_device, newcomer_device) = (device(60), device(61), device(62));
    let joined = fixture.bind(&there.state, &desktop, &used, &used_secret, 2_003);
    there.applies(&joined);

    let mut here = there.clone();
    let body = fixture.remove_device(1, lost.key());
    here.write(keeper, founder, 3_000, body);
    assert!(!here.state.has_open_invite(3_000));
    let proof = |device: &DeviceSigner, invite: &Event, secret: &InviteSigner| {
        secret
            .prove(fixture.workforce(), invite.id(), device.key())
            .unwrap()
    };
    let check = |device: &DeviceSigner, invite: &Event, secret: &InviteSigner| {
        let proof = proof(device, invite, secret);
        (here.state).check_join(&invite.id(), device.key(), &proof, 3_000)
    };
    assert_eq!(
        check(&prepared_device, &prepared, &prepared_secret),
        Err(JoinRefusal::Withdrawn)
    );
    // Its join may not have finished.
    assert_eq!(check(&desktop, &used, &used_secret), Ok(()));

    // Joins that a device which had not heard of the removal let through.
    let way_back = fixture.bind(
        &there.state,
        &prepared_device,
        &prepared,
        &prepared_secret,
        3_100,
    );
    there.applies(&way_back);
    let mallory = PrincipalSigner::from_bytes(&[63; 32]).unwrap();
    let as_member = fixture.join_member(
        &there.state,
        &newcomer_device,
        &mallory,
        &membership,
        &member_secret,
        3_101,
    );
    there.applies(&as_member);
    let by_joined = there.write(&prepared_device, founder, 3_102, create("void"));
    let by_mallory = there.write(&newcomer_device, &mallory, 3_103, create("void too"));
    // An invite of a device that is not removed, but came in by a void join, is as void.
    let secret = InviteSigner::generate([64; 32]);
    let invite = InviteCreated {
        kind: InviteKind::Device,
        invite: secret.key(),
        expires_ms: 99_000,
    };
    let invite = Signed::sign(&mallory, Some(fixture.workforce()), invite).unwrap();
    let invite = there.write(
        &newcomer_device,
        &mallory,
        3_104,
        EventBody::InviteCreated(invite),
    );
    let second = device(65);
    let bound = bound_by(&there.state, &second, &mallory, &invite, &secret, 3_105);
    there.applies(&bound);
    let by_second = there.write(&second, &mallory, 3_106, create("void as well"));
    there.write(&desktop, founder, 3_107, create("counts"));

    let before = here.clone();
    here.sync(&there);
    there.sync(&before);
    assert_eq!(here.state, there.state);
    assert_eq!(here.titles(), ["counts"]);
    assert!(here.state.member(&mallory.key()).is_none());
    for joined in [&prepared_device, &newcomer_device, &second] {
        assert_eq!(here.state.principal_of(&joined.key()), None);
    }
    assert_eq!(
        here.void(prepared_device.key()),
        sorted(&[&way_back, &by_joined])
    );
    assert_eq!(
        here.void(newcomer_device.key()),
        sorted(&[&as_member, &by_mallory, &invite])
    );
    assert_eq!(here.void(second.key()), sorted(&[&bound, &by_second]));
}

#[test]
fn an_invite_that_was_void_when_the_removal_came_binds_nobody() {
    let fixture = Fixture::new(2);
    let [lost, keeper] = &fixture.devices[..] else {
        unreachable!()
    };
    let mut here = Peer::new(&fixture);
    let mut there = here.clone();
    let body = fixture.remove_device(1, lost.key());
    let removal = here.write(keeper, &fixture.founder, 2_000, body);
    let (invite, secret) = fixture.invite(&there.state, 1_500, 99_000);
    there.applies(&invite);
    let joiner = device(60);
    let bound = fixture.bind(&there.state, &joiner, &invite, &secret, 1_501);
    there.applies(&bound);

    here.sync(&there);
    assert_eq!(here.void(lost.key()), [invite.id()]);
    assert_eq!(here.void(joiner.key()), [bound.id()]);
    assert_eq!(here.state.invite(&invite.id()), None);
    there.applies(&removal);
    assert_eq!(here.state, there.state);
}

#[test]
fn two_devices_that_remove_each_other_at_the_same_time_are_both_removed() {
    let fixture = Fixture::new(3);
    let [one, two, third] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut first = Peer::new(&fixture);
    let mut second = first.clone();
    let by_one = first.write(one, founder, 2_000, fixture.remove_device(0, two.key()));
    let after_one = first.write(one, founder, 2_001, create("by one"));
    // Two removes a third device as well: that has no part in the circle, and is void.
    let rampage = second.write(two, founder, 1_500, fixture.remove_device(1, third.key()));
    let by_two = second.write(two, founder, 2_000, fixture.remove_device(1, one.key()));
    let after_two = second.write(two, founder, 2_001, create("by two"));

    let before = first.clone();
    first.sync(&second);
    second.sync(&before);
    assert_eq!(first.state, second.state);
    let removed = |device: &DeviceSigner| {
        let removal = first.state.removal_of(device.key());
        removal.map(|removal| removal.stamp.id)
    };
    assert_eq!(removed(one), Some(by_two.id()));
    assert_eq!(removed(two), Some(by_one.id()));
    assert_eq!(removed(third), None);
    assert_eq!(first.void(one.key()), [after_one.id()]);
    assert_eq!(first.void(two.key()), sorted(&[&rampage, &after_two]));
    assert_eq!(first.titles(), Vec::<&str>::new());
}

#[test]
fn a_device_that_knows_of_its_removal_removes_nobody() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let mut peer = Peer::new(&fixture);
    let founder = &fixture.founder;
    peer.write(keeper, founder, 2_000, fixture.remove_device(0, lost.key()));
    let answer = fixture.remove_device(1, keeper.key());
    let answer = peer.write(lost, founder, 2_001, answer);
    assert!(peer.state.removal_of(keeper.key()).is_none());
    assert_eq!(peer.void(lost.key()), [answer.id()]);
}

/// The founder removes a machine of a member that removed another one of theirs: that removal is
/// void, and what the other machine wrote counts again.
#[test]
fn what_a_void_removal_had_made_void_counts_again() {
    let fixture = Fixture::new(1);
    let (member, laptop) = (&fixture.member, &fixture.member_device);
    let mut here = Peer::new(&fixture);
    let secret = InviteSigner::generate([64; 32]);
    let invite = InviteCreated {
        kind: InviteKind::Device,
        invite: secret.key(),
        expires_ms: 99_000,
    };
    let invite = Signed::sign(member, Some(fixture.workforce()), invite).unwrap();
    let invite = here.write(laptop, member, 2_000, EventBody::InviteCreated(invite));
    let desktop = device(60);
    here.applies(&bound_by(
        &here.state,
        &desktop,
        member,
        &invite,
        &secret,
        2_001,
    ));
    let base = here.clone();

    let mut elsewhere = base.clone();
    elsewhere.write(&desktop, member, 2_100, create("by the desktop"));
    let mut stolen = base.clone();
    let body = removal(member, fixture.workforce(), laptop.key(), desktop.key());
    stolen.write(laptop, member, 2_200, body);
    here.sync(&elsewhere);
    here.sync(&stolen);
    assert_eq!(here.titles(), Vec::<&str>::new());
    let mut founders = base;
    founders.write(
        &fixture.devices[0],
        &fixture.founder,
        2_300,
        fixture.remove_device(0, laptop.key()),
    );
    here.sync(&founders);
    assert_eq!(here.titles(), ["by the desktop"]);
    assert_eq!(here.void(laptop.key()).len(), 1);
    assert!(here.state.removal_of(desktop.key()).is_none());

    let mut other_order = founders;
    other_order.sync(&stolen);
    other_order.sync(&elsewhere);
    assert_eq!(other_order.state, here.state);
}

#[test]
fn of_several_removals_an_event_has_to_be_in_the_past_of_each() {
    let fixture = Fixture::new(3);
    let [one, two, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut first = Peer::new(&fixture);
    first.write(lost, founder, 2_000, create("seen by both"));
    let mut second = first.clone();
    second.write(lost, founder, 2_001, create("seen by one"));
    let early = first.write(one, founder, 2_500, fixture.remove_device(0, lost.key()));
    second.write(two, founder, 2_600, fixture.remove_device(1, lost.key()));
    first.sync(&second);
    assert_eq!(first.titles(), ["seen by both"]);
    assert_eq!(first.state.removals().len(), 2);
    let removal = first.state.removal_of(lost.key()).unwrap();
    assert_eq!(removal.stamp.id, early.id());
}

#[test]
fn of_a_feed_that_equivocated_only_the_branch_the_removal_had_seen_counts() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut here = Peer::new(&fixture);
    here.write(lost, founder, 2_000, create("common"));
    let mut there = here.clone();
    here.write(lost, founder, 2_001, create("seen branch"));
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    // As many events as the seen branch, so that their `seq` tells nothing.
    let unseen = there.write(lost, founder, 2_002, create("unseen branch"));
    let before = here.clone();
    here.sync(&there);
    there.sync(&before);
    assert_eq!(here.titles(), ["common", "seen branch"]);
    assert_eq!(here.void(lost.key()), [unseen.id()]);
    assert_eq!(here.state, there.state);
}

#[test]
fn a_fork_takes_in_nothing_that_was_void_in_its_parent() {
    let fixture = Fixture::new(3);
    let [keeper, _, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut parent = Peer::new(&fixture);
    parent.write(lost, founder, 2_000, create("seen"));
    let mut there = parent.clone();
    let body = fixture.remove_device(0, lost.key());
    parent.write(keeper, founder, 3_000, body);
    let void = there.write(lost, founder, 2_500, create("void"));
    there.write(
        &fixture.member_device,
        &fixture.member,
        2_600,
        comment(ItemId::from(void.id()), "on a void task"),
    );
    parent.sync(&there);

    let genesis = fixture.fork(&parent.state, founder, 9_000);
    let mut fork = Peer::empty();
    fork.applies(&genesis);
    while fork.state.history_incomplete() {
        let wanted = fork.state.missing_parents();
        for event in parent
            .log
            .iter()
            .filter(|event| wanted.contains(&event.id()))
        {
            fork.applies(event);
        }
    }
    assert_eq!(fork.titles(), ["seen"]);
    assert!(!fork.state.counts(&void));
    assert_eq!(fork.state.removals().len(), 0);

    // A removal in the fork folds the history again to the same.
    let later = fork.state.clone();
    let body = create("in the fork");
    let builder = later.builder(
        fixture.member_device.key(),
        Actor::Principal(fixture.member.key()),
        9_100,
    );
    let late = builder.unwrap().sign(&fixture.member_device, body).unwrap();
    let workforce = fork.state.workforce_id().unwrap();
    let body = removal(
        founder,
        workforce,
        keeper.key(),
        fixture.member_device.key(),
    );
    let removed = (later.builder(keeper.key(), Actor::Principal(founder.key()), 9_100))
        .unwrap()
        .sign(keeper, body)
        .unwrap();
    let mut other_order = fork.clone();
    fork.applies(&late);
    assert_eq!(fork.titles(), ["in the fork", "seen"]);
    fork.applies(&removed);
    other_order.applies(&removed);
    other_order.applies(&late);
    assert_eq!(fork.titles(), ["seen"]);
    assert_eq!(fork.state, other_order.state);
}

fn commit(byte: u8) -> CommitId {
    CommitId::Git(format!("{byte:02x}").repeat(20).parse().unwrap())
}

fn state_of(peer: &Peer, task: TaskId) -> TaskState {
    match peer.state.task(task) {
        Some(TaskEntry::Live(live)) => live.state(),
        entry => panic!("a live task, not {entry:?}"),
    }
}

/// `coder` works on a task on `device`, as its daemon writes it.
fn at_work(peer: &mut Peer, fixture: &Fixture, device: usize, task: TaskId, now_ms: u64) -> Event {
    let signer = &fixture.devices[device];
    let started = peer.write(
        signer,
        &fixture.founder,
        now_ms,
        start_session("coder", task),
    );
    let active = moved_by(task, TaskState::Active, started.id().into());
    peer.write(signer, &fixture.founder, now_ms + 1, active);
    started
}

/// A workforce with the agent `coder` and a task.
fn with_task(fixture: &Fixture) -> (Peer, TaskId) {
    let mut peer = Peer::new(fixture);
    let keeper = &fixture.devices[0];
    peer.write(keeper, &fixture.founder, 2_000, define_agent("coder"));
    let task = peer.write(keeper, &fixture.founder, 2_001, create("work"));
    (peer, task.id().into())
}

#[test]
fn the_removal_ends_the_sessions_of_the_device_and_opens_what_it_worked_on() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut here, task) = with_task(&fixture);
    let session = at_work(&mut here, &fixture, 1, task, 2_010).id().into();
    let mut there = here.clone();
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));

    let ended = |peer: &Peer| peer.state.session(session).unwrap().ended().unwrap().reason;
    assert_eq!(ended(&here), EndReason::DeviceRemoved);
    assert_eq!(state_of(&here, task), TaskState::Open);
    assert!(here.state.holder(task, &SessionRole::Work).is_none());

    // What the device says of the session later is void, also when it said so before the removal.
    let submitted = moved_by(task, TaskState::Review, session);
    there.write(lost, founder, 2_500, submitted);
    there.write(lost, founder, 2_501, submit_session(session, commit(1)));
    let before = here.clone();
    here.sync(&there);
    there.sync(&before);
    assert_eq!(here.state, there.state);
    assert_eq!(ended(&here), EndReason::DeviceRemoved);
    assert_eq!(state_of(&here, task), TaskState::Open);

    // The next session takes the task as any other, and is what took it over.
    let next = at_work(&mut here, &fixture, 0, task, 3_010).id().into();
    assert_eq!(state_of(&here, task), TaskState::Active);
    let session = here.state.session(session).unwrap();
    let after = here.state.taken_over_by(session).unwrap();
    assert_eq!(after.id(), next);
}

#[test]
fn work_that_the_removed_device_had_submitted_stays_in_review() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut peer, task) = with_task(&fixture);
    let session = at_work(&mut peer, &fixture, 1, task, 2_010).id().into();
    let submitted = moved_by(task, TaskState::Review, session);
    peer.write(lost, founder, 2_020, submitted);
    let mut cut_short = peer.clone();
    peer.write(lost, founder, 2_021, submit_session(session, commit(1)));
    for peer in [&mut peer, &mut cut_short] {
        peer.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    }
    let session_of = |peer: &Peer| peer.state.session(session).unwrap().ended().unwrap().reason;
    assert_eq!(state_of(&peer, task), TaskState::Review);
    assert_eq!(session_of(&peer), EndReason::Submitted);
    // The removal had seen the move and not what was submitted: there is nothing to review.
    assert_eq!(state_of(&cut_short, task), TaskState::Open);
    assert_eq!(session_of(&cut_short), EndReason::DeviceRemoved);
}

#[test]
fn a_task_that_another_device_works_on_meanwhile_stays_active() {
    let fixture = Fixture::new(3);
    let [keeper, lost, _] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut here, task) = with_task(&fixture);
    let first: SessionId = at_work(&mut here, &fixture, 1, task, 2_010).id().into();
    // A third device started on it too, before it heard of the first session or of the removal.
    let mut third = here.clone();
    let second = at_work(&mut third, &fixture, 2, task, 2_020);
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    assert_eq!(state_of(&here, task), TaskState::Open);
    let mut outclaimed = third.clone();
    here.sync(&third);
    assert_eq!(state_of(&here, task), TaskState::Active);
    let holder = here.state.holder(task, &SessionRole::Work).unwrap();
    assert_eq!(SessionId::from(second.id()), holder.id());
    assert_ne!(first, holder.id());

    // Had it given way to the first session before it heard of the removal, the task is open.
    let gave_way = end_session(second.id().into(), EndReason::Outclaimed);
    outclaimed.write(&fixture.devices[2], founder, 3_500, gave_way);
    here.sync(&outclaimed);
    assert_eq!(state_of(&here, task), TaskState::Open);
}

#[test]
fn no_event_ends_a_session_as_that_of_a_removed_device() {
    let fixture = Fixture::new(1);
    let (mut peer, task) = with_task(&fixture);
    let session = at_work(&mut peer, &fixture, 0, task, 2_010).id().into();
    let ended = end_session(session, EndReason::DeviceRemoved);
    let event = fixture.author(&peer.state, 0, 2_020, ended);
    assert_eq!(
        peer.receive(&event),
        Err(Invalid::EndedByNoRemoval(session))
    );
}

#[test]
fn the_claim_of_a_removed_device_on_a_merge_is_free() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut peer, task) = with_task(&fixture);
    peer.write(lost, founder, 2_010, merge_claimed(task, commit(1)));
    let presence = Presence::new(2_010, [(lost.key(), 2_010)]);
    let holder = |peer: &Peer| {
        let (here, now_ms) = (keeper.key(), 2_020);
        (peer.state)
            .merge_holder(task, commit(1), here, &presence, now_ms)
            .map(|claim| claim.device)
    };
    assert_eq!(holder(&peer), Some(lost.key()));
    peer.write(keeper, founder, 2_015, fixture.remove_device(0, lost.key()));
    assert_eq!(holder(&peer), None);
    assert!(!peer.state.may_merge(lost.key()));
}

/// The removed device merged after the others last heard from it, and a third device, which did
/// not know of the removal, merged on top of that.
#[test]
fn a_void_merge_is_off_the_chain_and_so_is_what_was_built_on_it() {
    let fixture = Fixture::new(3);
    let [keeper, lost, third] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut here, task) = with_task(&fixture);
    let other: TaskId = here
        .write(keeper, founder, 2_002, create("other"))
        .id()
        .into();
    for task in [task, other] {
        here.write(keeper, founder, 2_003, moved(task, TaskState::Review));
    }
    here.write(keeper, founder, 2_004, target_moved(commit(1), commit(0)));
    let mut there = here.clone();
    let merge = merged_onto(task, commit(8), commit(2), commit(1));
    there.write(lost, founder, 2_010, merge);
    there.write(lost, founder, 2_011, moved(task, TaskState::Done));
    let on_top = merged_onto(other, commit(9), commit(3), commit(2));
    there.write(third, founder, 2_020, on_top);
    there.write(third, founder, 2_021, moved(other, TaskState::Done));
    assert_eq!(there.state.target_commit(&main_branch()), Some(commit(3)));

    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    here.sync(&there);
    assert_eq!(here.state.target_commit(&main_branch()), Some(commit(1)));
    assert_eq!(state_of(&here, task), TaskState::Review);
    let Some(TaskEntry::Live(live)) = here.state.task(task) else {
        unreachable!()
    };
    assert_eq!(live.all_merges().count(), 0);
    // A repository that is still at either merge was moved there by the log, not by a push.
    let mut been_at: Vec<CommitId> = (here.state.target_moves(&main_branch()))
        .map(|step| step.commit)
        .collect();
    been_at.sort();
    assert_eq!(been_at, [commit(1), commit(2), commit(3)]);
    // The one on top lost its fork, and its own device sends it back.
    let presence = Presence::new(3_000, []);
    assert_eq!(
        here.state.lost_merges(third.key(), &presence, 3_001),
        [other]
    );
    assert!(
        here.state
            .lost_merges(keeper.key(), &presence, 3_001)
            .is_empty()
    );
    assert!(here.state.lost_pushes(founder.key()).is_empty());
}

#[test]
fn without_another_move_the_target_is_where_the_void_merge_found_it() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut here, task) = with_task(&fixture);
    let mut there = here.clone();
    let merge = merged_onto(task, commit(8), commit(2), commit(1));
    there.write(lost, founder, 2_010, merge);
    let next = merged_onto(task, commit(9), commit(3), commit(2));
    there.write(lost, founder, 2_011, next);
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    here.sync(&there);
    assert_eq!(here.state.target_commit(&main_branch()), Some(commit(1)));
    assert!(here.state.target_tip(&main_branch()).is_none());
    let merge = merged_onto(task, commit(8), commit(4), commit(1));
    here.write(keeper, founder, 3_010, merge);
    assert_eq!(here.state.target_commit(&main_branch()), Some(commit(4)));
}

/// A merge of the device that counts lost its fork: any device sends the task back at once.
#[test]
fn a_lost_merge_of_a_removed_device_is_sent_back_by_any_other() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let (mut here, task) = with_task(&fixture);
    here.write(keeper, founder, 2_004, target_moved(commit(1), commit(0)));
    let mut there = here.clone();
    here.write(keeper, founder, 2_005, target_moved(commit(2), commit(1)));
    let merge = merged_onto(task, commit(8), commit(3), commit(1));
    there.write(lost, founder, 2_010, merge);
    there.write(lost, founder, 2_011, moved(task, TaskState::Done));
    here.sync(&there);
    let presence = Presence::new(2_010, [(lost.key(), 2_010)]);
    let sent_back = |peer: &Peer| peer.state.lost_merges(keeper.key(), &presence, 2_020);
    assert!(sent_back(&here).is_empty());
    here.write(keeper, founder, 2_015, fixture.remove_device(0, lost.key()));
    assert_eq!(sent_back(&here), [task]);
}

#[test]
fn the_removed_device_can_check_what_the_others_refuse_it_with() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let there = Peer::new(&fixture);
    let signed = |body: EventBody| SignedRemoval::of(&body).expect("a removal");
    let by = |signer: &PrincipalSigner, device: &DeviceSigner| {
        signed(removal(
            signer,
            fixture.workforce(),
            keeper.key(),
            device.key(),
        ))
    };
    let shows = |signed: &SignedRemoval, device: &DeviceSigner| {
        there.state.shows_removal(signed, device.key())
    };
    let of_lost = by(&fixture.founder, lost);
    assert!(shows(&of_lost, lost));
    assert!(!shows(&of_lost, keeper), "it names another device");
    // A member removes their own devices, and an owner those of every member.
    assert!(shows(
        &by(&fixture.founder, &fixture.member_device),
        &fixture.member_device
    ));
    assert!(shows(
        &by(&fixture.member, &fixture.member_device),
        &fixture.member_device
    ));
    assert!(!shows(&by(&fixture.member, lost), lost));
    let stranger = PrincipalSigner::from_bytes(&[90; 32]).unwrap();
    assert!(!shows(&by(&stranger, lost), lost));

    let elsewhere = signed(removal(
        &fixture.founder,
        crate::id::WorkforceId::from(EventId::of(b"another workforce")),
        keeper.key(),
        lost.key(),
    ));
    assert!(!shows(&elsewhere, lost));
    let SignedRemoval::Device(mut changed) = of_lost else {
        unreachable!("a device was removed")
    };
    changed.statement.device = keeper.key();
    let changed = SignedRemoval::Device(changed);
    assert!(!shows(&changed, keeper), "nobody signed this");

    // An owner removes a member with all their machines; the member does not sign that.
    let of_member = |signer: &PrincipalSigner, principal: &PrincipalSigner| {
        let workforce = fixture.workforce();
        signed(member_removal(
            signer,
            workforce,
            keeper.key(),
            principal.key(),
        ))
    };
    let of_grace = of_member(&fixture.founder, &fixture.member);
    assert!(shows(&of_grace, &fixture.member_device));
    assert!(!shows(&of_grace, lost), "it is of another member");
    let by_herself = of_member(&fixture.member, &fixture.member);
    assert!(!shows(&by_herself, &fixture.member_device));
}

#[test]
fn a_device_that_knows_of_its_removal_writes_nothing_more_and_cannot_join_again() {
    let fixture = Fixture::new(2);
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let founder = &fixture.founder;
    let mut peer = Peer::new(&fixture);
    let check = |peer: &Peer| {
        (peer.state).check_actor(lost.key(), &fixture.founder_actor(), &create("late"))
    };
    assert_eq!(check(&peer), Ok(()));
    peer.write(keeper, founder, 2_000, fixture.remove_device(0, lost.key()));
    let by = "@ada".to_string();
    assert_eq!(check(&peer), Err(PolicyViolation::AuthorRemoved { by }));

    let (invite, secret) = fixture.invite(&peer.state, 2_001, 99_000);
    peer.applies(&invite);
    let proof = (secret.prove(fixture.workforce(), invite.id(), lost.key())).unwrap();
    assert_eq!(
        (peer.state).check_join(&invite.id(), lost.key(), &proof, 2_002),
        Err(JoinRefusal::Removed)
    );
}
