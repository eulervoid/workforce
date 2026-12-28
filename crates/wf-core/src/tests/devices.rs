use std::str::FromStr;

use crate::event::{DeviceBound, Event, EventBody};
use crate::hlc::Hlc;
use crate::hold::HoldScope;
use crate::id::TaskId;
use crate::identity::{Actor, DeviceSigner, InviteSigner, PrincipalSigner};
use crate::invite::{InviteCode, InviteCodeError, JoinRefusal};
use crate::session::{EndReason, SessionRole};
use crate::state::{Disposition, State, Trust};
use crate::testing::*;
use crate::validate::Invalid;

fn receive(state: &mut State, event: Event) -> Result<Disposition, Invalid> {
    state
        .receive(event, Trust::Untrusted)
        .map(|received| received.disposition)
}

fn joiner(seed: u8) -> DeviceSigner {
    DeviceSigner::from_bytes(&[seed; 32]).unwrap()
}

#[test]
fn a_device_joins_with_an_invite_and_its_events_are_admitted() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    let vm = joiner(60);
    assert!(state.principal_of(&vm.key()).is_none());

    let bound = fixture.bind(&state, &vm, &invite, &secret, 2_001);
    assert_eq!(receive(&mut state, bound), Ok(Disposition::Applied));
    assert_eq!(state.principal_of(&vm.key()), Some(fixture.founder.key()));
    assert!(
        state
            .member(&fixture.founder.key())
            .unwrap()
            .devices
            .contains(&vm.key())
    );

    let item = state
        .builder(vm.key(), fixture.founder_actor(), 2_002)
        .unwrap()
        .sign(&vm, create("from the vm"))
        .unwrap();
    assert_eq!(receive(&mut state, item), Ok(Disposition::Applied));
}

#[test]
fn an_unbound_device_cannot_write_anything_else() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let stranger = joiner(61);
    let event = state
        .builder(stranger.key(), fixture.founder_actor(), 2_000)
        .unwrap()
        .sign(&stranger, create("x"))
        .unwrap();
    assert_eq!(
        receive(&mut state, event),
        Err(Invalid::UnknownDevice(stranger.key()))
    );
}

#[test]
fn binding_rules() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    let vm = joiner(62);
    let other = joiner(63);

    let base = state.clone();
    let forged = |signer: &DeviceSigner, edit: &dyn Fn(&mut crate::event::EventContent)| {
        let mut content = fixture.bind(&base, signer, &invite, &secret, 2_001).content;
        edit(&mut content);
        Event::sign_content(content, signer).unwrap()
    };

    // A proof made for another device.
    let proof_for_other = secret
        .prove(fixture.workforce(), invite.id(), other.key())
        .unwrap();
    let wrong_device = forged(&vm, &|content| {
        content.body = EventBody::DeviceBound(DeviceBound {
            invite: invite.id(),
            proof: proof_for_other,
        })
    });
    assert_eq!(
        receive(&mut state, wrong_device),
        Err(Invalid::BadInviteProof)
    );

    // A proof from a key that is not the invite's.
    let impostor = InviteSigner::generate([7; 32]);
    let wrong_key = forged(&vm, &|content| {
        content.body = EventBody::DeviceBound(DeviceBound {
            invite: invite.id(),
            proof: impostor
                .prove(fixture.workforce(), invite.id(), vm.key())
                .unwrap(),
        })
    });
    assert_eq!(receive(&mut state, wrong_key), Err(Invalid::BadInviteProof));

    // The invite is not among the parents.
    let detached = forged(&vm, &|content| {
        content.deps = vec![fixture.genesis.id()];
    });
    assert_eq!(
        receive(&mut state, detached),
        Err(Invalid::InviteNotInParents)
    );

    // The invite does not exist.
    let missing = forged(&vm, &|content| {
        let EventBody::DeviceBound(bound) = &mut content.body else {
            unreachable!()
        };
        bound.invite = fixture.genesis.id();
        content.deps = vec![fixture.genesis.id()];
    });
    assert_eq!(
        receive(&mut state, missing),
        Err(Invalid::UnknownInvite(fixture.genesis.id()))
    );

    // `prev` is an event of another device.
    let late = forged(&vm, &|content| {
        content.seq = 2;
        content.prev = Some(invite.id());
    });
    assert_eq!(
        receive(&mut state, late),
        Err(Invalid::PrevMismatch { author: vm.key() })
    );
    let late_with_prev = {
        let first = fixture.bind(&state, &vm, &invite, &secret, 2_001);
        let mut after = state.clone();
        receive(&mut after, first.clone()).unwrap();
        let mut content = fixture.bind(&after, &vm, &invite, &secret, 2_002).content;
        content.hlc = Hlc::next_after(first.content.hlc, 2_002).unwrap();
        (after, Event::sign_content(content, &vm).unwrap())
    };
    let (mut after, second) = late_with_prev;
    // A device may join again.
    assert_eq!(receive(&mut after, second), Ok(Disposition::Applied));

    // Claiming to act for someone else.
    let impersonation = forged(&vm, &|content| {
        content.actor = crate::identity::Actor::Principal(fixture.member.key())
    });
    assert_eq!(
        receive(&mut state, impersonation),
        Err(Invalid::ActorMismatch)
    );
}

#[test]
fn only_members_can_publish_invites() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, _) = fixture.invite(&state, 2_000, 10_000);
    let EventBody::InviteCreated(signed) = &invite.content.body else {
        unreachable!()
    };
    let outsider = crate::identity::PrincipalSigner::generate([8; 32]);
    let forged_body = EventBody::InviteCreated(
        crate::identity::Signed::sign(
            &outsider,
            Some(fixture.workforce()),
            signed.statement.clone(),
        )
        .unwrap(),
    );
    let event = fixture.author(&state, 0, 2_001, forged_body);
    assert_eq!(
        receive(&mut state, event),
        Err(Invalid::NotAMember(outsider.key()))
    );

    // A member signing for another principal.
    let for_other = EventBody::InviteCreated(
        crate::identity::Signed::sign(
            &fixture.member,
            Some(fixture.workforce()),
            signed.statement.clone(),
        )
        .unwrap(),
    );
    let event = fixture.author(&state, 0, 2_002, for_other);
    assert_eq!(receive(&mut state, event), Err(Invalid::ActorMismatch));
}

#[test]
fn the_handshake_refuses_expired_redeemed_and_forged_requests() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    let vm = joiner(64);
    let proof = secret
        .prove(fixture.workforce(), invite.id(), vm.key())
        .unwrap();

    assert_eq!(
        state.check_join(&invite.id(), vm.key(), &proof, 5_000),
        Ok(())
    );
    assert_eq!(
        state.check_join(&invite.id(), vm.key(), &proof, 10_000),
        Err(JoinRefusal::Expired)
    );
    assert_eq!(
        state.check_join(&fixture.genesis.id(), vm.key(), &proof, 5_000),
        Err(JoinRefusal::UnknownInvite)
    );
    let other = joiner(65);
    assert_eq!(
        state.check_join(&invite.id(), other.key(), &proof, 5_000),
        Err(JoinRefusal::BadProof)
    );

    let bound = fixture.bind(&state, &vm, &invite, &secret, 2_001);
    receive(&mut state, bound).unwrap();
    assert_eq!(
        state.check_join(&invite.id(), vm.key(), &proof, 5_000),
        Ok(()),
        "the device that redeemed it may ask again"
    );
    let other_proof = secret
        .prove(fixture.workforce(), invite.id(), other.key())
        .unwrap();
    assert_eq!(
        state.check_join(&invite.id(), other.key(), &other_proof, 5_000),
        Err(JoinRefusal::Redeemed)
    );
}

#[test]
fn a_leaked_invite_redeemed_twice_binds_both_and_flags_them_on_every_peer() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    let (first, second) = (joiner(66), joiner(67));
    let bound_first = fixture.bind(&state, &first, &invite, &secret, 2_001);
    let bound_second = fixture.bind(&state, &second, &invite, &secret, 2_002);

    let mut one = state.clone();
    receive(&mut one, bound_first.clone()).unwrap();
    receive(&mut one, bound_second.clone()).unwrap();
    let mut other = state.clone();
    receive(&mut other, bound_second).unwrap();
    receive(&mut other, bound_first).unwrap();
    assert_eq!(one, other);

    let flagged: Vec<_> = one
        .devices()
        .filter(|info| info.invite_redeemed_twice)
        .map(|info| info.device)
        .collect();
    assert_eq!(flagged.len(), 2);
    assert!(flagged.contains(&first.key()) && flagged.contains(&second.key()));
    assert!(
        !one.devices()
            .find(|info| info.device == fixture.devices[0].key())
            .unwrap()
            .invite_redeemed_twice
    );
}

#[test]
fn a_device_bound_twice_by_forked_roots_has_one_principal_everywhere() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (invite, secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    let vm = joiner(68);
    let early = fixture.bind(&state, &vm, &invite, &secret, 2_001);
    let late = fixture.bind(&state, &vm, &invite, &secret, 2_005);
    let mut one = state.clone();
    receive(&mut one, early.clone()).unwrap();
    receive(&mut one, late.clone()).unwrap();
    let mut other = state.clone();
    receive(&mut other, late).unwrap();
    receive(&mut other, early).unwrap();
    assert_eq!(one, other);
    assert_eq!(one.equivocations().count(), 1);
}

/// The key `vm` redeemed two invites at the same time: a member invite as `hopper` on the replica
/// `as_hopper`, and before that a device invite of the founder in the event `as_founder`, which
/// that replica has not heard of.
struct BoundToTwo {
    fixture: Fixture,
    vm: DeviceSigner,
    hopper: PrincipalSigner,
    /// What both replicas had before.
    before: State,
    as_founder: Event,
    as_hopper: State,
    /// What was written on `as_hopper` since `before`, the join first.
    written: Vec<Event>,
}

impl BoundToTwo {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut before = fixture.state();
        let (device_invite, device_secret) = fixture.invite(&before, 2_000, 10_000);
        receive(&mut before, device_invite.clone()).unwrap();
        let (member_invite, member_secret) =
            fixture.member_invite(&before, "hopper", 2_001, 10_000);
        receive(&mut before, member_invite.clone()).unwrap();
        let vm = joiner(70);
        let hopper = PrincipalSigner::from_bytes(&[71; 32]).unwrap();
        let as_founder = fixture.bind(&before, &vm, &device_invite, &device_secret, 2_002);
        let join =
            fixture.join_member(&before, &vm, &hopper, &member_invite, &member_secret, 2_003);
        let mut both = Self {
            as_hopper: before.clone(),
            fixture,
            vm,
            hopper,
            before,
            as_founder,
            written: Vec::new(),
        };
        both.write(join);
        both
    }

    fn write(&mut self, event: Event) {
        assert_eq!(
            receive(&mut self.as_hopper, event.clone()),
            Ok(Disposition::Applied)
        );
        self.written.push(event);
    }

    /// `device` writes the next event as hopper, or as the daemon of hopper.
    fn write_as(&mut self, device: &DeviceSigner, actor: Actor, body: EventBody) -> Event {
        let event = (self.as_hopper)
            .builder(device.key(), actor, 3_000)
            .unwrap()
            .sign(device, body)
            .unwrap();
        self.write(event.clone());
        event
    }

    fn write_on_vm(&mut self, body: EventBody) -> Event {
        let vm = self.vm.clone();
        self.write_as(&vm, Actor::Principal(self.hopper.key()), body)
    }

    /// The state of every replica: the same whether the binding to the founder arrives before what
    /// was written as hopper or after it.
    fn converged(&self) -> State {
        let mut founder_first = self.before.clone();
        let bound = std::iter::once(&self.as_founder);
        for event in bound.chain(&self.written) {
            assert_eq!(
                receive(&mut founder_first, event.clone()),
                Ok(Disposition::Applied)
            );
        }
        let mut hopper_first = self.as_hopper.clone();
        receive(&mut hopper_first, self.as_founder.clone()).unwrap();
        assert_eq!(founder_first, hopper_first);
        assert_eq!(
            founder_first.principal_of(&self.vm.key()),
            Some(self.fixture.founder.key()),
            "the earliest binding"
        );
        founder_first
    }
}

#[test]
fn what_a_device_bound_to_two_principals_writes_is_admitted_in_every_order() {
    let mut both = BoundToTwo::new();
    let task = TaskId::from(both.write_on_vm(create("by hopper")).id());
    both.write_on_vm(comment(task, "and more"));

    let state = both.converged();
    let task = state.live_tasks().find(|live| live.id() == task).unwrap();
    assert_eq!(*task.author(), Actor::Principal(both.hopper.key()));
}

#[test]
fn a_device_bound_to_two_principals_writes_as_the_one_its_feed_began_with() {
    let both = BoundToTwo::new();
    let state = both.converged();
    let as_founder = both.fixture.founder_actor();
    let after = |state: &State, actor: Actor| {
        let event = (state.builder(both.vm.key(), actor, 3_000).unwrap())
            .sign(&both.vm, create("a task"))
            .unwrap();
        (event.content.prev, event)
    };
    let (prev, impersonating) = after(&both.as_hopper, as_founder);
    assert_eq!(prev, Some(both.written[0].id()));
    for state in [&both.as_hopper, &state] {
        assert_eq!(
            receive(&mut state.clone(), impersonating.clone()),
            Err(Invalid::ActorMismatch)
        );
    }
}

#[test]
fn a_device_bound_to_two_principals_is_held_by_the_one_the_author_had_seen() {
    let mut both = BoundToTwo::new();
    let scope = HoldScope::Device(both.vm.key());
    let hold = both.write_on_vm(place_hold(scope));
    both.write_on_vm(lift_hold(&hold));
    both.converged();

    // The founder has not seen that the device is theirs too.
    let by_founder = both
        .fixture
        .author(&both.as_hopper, 0, 3_000, place_hold(scope));
    for mut state in [both.as_hopper.clone(), both.converged()] {
        assert_eq!(
            receive(&mut state, by_founder.clone()),
            Err(Invalid::HoldOnAnotherPrincipalsDevice(both.vm.key()))
        );
    }
}

#[test]
fn a_session_of_a_device_bound_to_two_principals_is_taken_over_by_the_one_who_started_it() {
    let mut both = BoundToTwo::new();
    let task = TaskId::from(both.write_on_vm(create("by hopper")).id());
    both.write_on_vm(define_agent("coder"));
    let session = both.write_on_vm(start_session("coder", task)).id().into();
    let (invited, secret) = device_invited_by(&both.as_hopper, &both.hopper, [72; 32]);
    let invite = both.write_on_vm(invited);
    let desktop = joiner(73);
    let bound = bound_by(
        &both.as_hopper,
        &desktop,
        &both.hopper,
        &invite,
        &secret,
        3_000,
    );
    both.write(bound);

    let role = SessionRole::Work;
    let state = both.converged();
    assert_eq!(state.ensure_takeable(task, &role, desktop.key()), Ok(()));
    let of_founder = both.fixture.devices[0].key();
    assert!(state.ensure_takeable(task, &role, of_founder).is_err());

    both.write_as(
        &desktop,
        Actor::Daemon(both.hopper.key()),
        end_session(session, EndReason::LeaseExpired),
    );
    assert!(!both.converged().session(session).unwrap().is_live());
}

#[test]
fn invite_codes_round_trip() {
    let fixture = Fixture::new(2);
    let secret = InviteSigner::generate([7; 32]);
    let invite = crate::id::EventId::of(b"invite");
    let code = InviteCode::new(
        fixture.workforce(),
        invite,
        &secret,
        vec![fixture.devices[0].key(), fixture.devices[1].key()],
    );
    let text = code.to_string();
    assert!(text.starts_with("wfi2"));
    let debug = format!("{code:?}");
    assert!(debug.contains("<redacted>"));
    assert!(!debug.contains(&data_encoding::HEXLOWER.encode(&secret.to_bytes())));
    let parsed = InviteCode::from_str(&text).unwrap();
    assert_eq!(parsed, code);
    let device = joiner(70);
    let proof = parsed.prove(device.key()).unwrap();
    assert!(
        secret
            .key()
            .verify_proof(fixture.workforce(), invite, device.key(), &proof)
            .is_ok()
    );
}

#[test]
fn a_mistyped_invite_code_is_refused_as_mistyped() {
    let fixture = Fixture::new(1);
    let text = InviteCode::new(
        fixture.workforce(),
        crate::id::EventId::of(b"invite"),
        &InviteSigner::generate([7; 32]),
        vec![fixture.devices[0].key()],
    )
    .to_string();
    let refusal = |text: &str| InviteCode::from_str(text).unwrap_err();
    for (index, right) in text.char_indices().skip("wfi2".len()) {
        let wrong = if right == 'a' { 'b' } else { 'a' };
        let mut mistyped = text.clone();
        mistyped.replace_range(index..=index, &wrong.to_string());
        assert_eq!(refusal(&mistyped), InviteCodeError::Mistyped, "{mistyped}");
    }
    let cut_off = &text[..text.len() - 8];
    for mistyped in [cut_off, "wfi2", "wfi2!!!"] {
        assert_eq!(refusal(mistyped), InviteCodeError::Mistyped, "{mistyped}");
    }
    assert_eq!(refusal("wfx1abc"), InviteCodeError::WrongPrefix);
    let older = text.replacen("wfi2", "wfi1", 1);
    assert_eq!(refusal(&older), InviteCodeError::OtherVersion);
}
