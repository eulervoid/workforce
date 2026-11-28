//! Member invites: a new principal joins with a key of their own (SPEC §14, Joining).

use crate::event::{DeviceBound, Event, EventBody, MemberJoined};
use crate::id::WorkforceId;
use crate::identity::{Actor, DeviceSigner, InviteSigner, PrincipalSigner, Role, Signed};
use crate::refs::Mention;
use crate::resolve::MentionTarget;
use crate::state::{Disposition, State, Trust};
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

fn receive(state: &mut State, event: Event) -> Result<Disposition, Invalid> {
    state
        .receive(event, Trust::Untrusted)
        .map(|received| received.disposition)
}

fn device(seed: u8) -> DeviceSigner {
    DeviceSigner::from_bytes(&[seed; 32]).unwrap()
}

fn principal(seed: u8) -> PrincipalSigner {
    PrincipalSigner::from_bytes(&[seed; 32]).unwrap()
}

/// The next event of `device` on `state`, acting as `principal`.
fn author(
    state: &State,
    device: &DeviceSigner,
    principal: &PrincipalSigner,
    now_ms: u64,
    body: EventBody,
) -> Event {
    state
        .builder(device.key(), Actor::Principal(principal.key()), now_ms)
        .unwrap()
        .sign(device, body)
        .unwrap()
}

/// A state with a member invite for `handle` applied.
fn invited(fixture: &Fixture, handle: &str) -> (State, Event, InviteSigner) {
    let mut state = fixture.state();
    let (invite, secret) = fixture.member_invite(&state, handle, 2_000, 10_000);
    receive(&mut state, invite.clone()).unwrap();
    (state, invite, secret)
}

fn mention(name: &str) -> Mention {
    Mention::Short(name.into())
}

#[test]
fn a_joined_member_writes_events_and_invites_their_own_devices() {
    let fixture = Fixture::new(1);
    let (mut state, invite, secret) = invited(&fixture, "hopper");
    let hopper = principal(30);
    let laptop = device(31);

    let joined = fixture.join_member(&state, &laptop, &hopper, &invite, &secret, 2_001);
    assert_eq!(receive(&mut state, joined), Ok(Disposition::Applied));
    let member = state.member(&hopper.key()).unwrap();
    assert_eq!(
        (member.handle.as_str(), member.role),
        ("hopper", Role::Member)
    );
    assert!(member.devices.contains(&laptop.key()));
    assert_eq!(state.principal_of(&laptop.key()), Some(hopper.key()));
    assert_eq!(
        state.mention(&mention("hopper")),
        Some(MentionTarget::Principal(hopper.key()))
    );

    let item = author(&state, &laptop, &hopper, 2_002, create("task", "by hopper"));
    assert_eq!(receive(&mut state, item.clone()), Ok(Disposition::Applied));
    let written = state
        .live_items()
        .find(|written| written.id() == item.id().into())
        .unwrap();
    assert_eq!(*written.author(), Actor::Principal(hopper.key()));

    // Another device of the new member, by an invite of their own.
    let device_secret = InviteSigner::generate([32; 32]);
    let device_invite = author(
        &state,
        &laptop,
        &hopper,
        2_003,
        EventBody::InviteCreated(
            Signed::sign(
                &hopper,
                Some(fixture.workforce()),
                crate::event::InviteCreated {
                    kind: crate::event::InviteKind::Device,
                    invite: device_secret.key(),
                    expires_ms: 10_000,
                },
            )
            .unwrap(),
        ),
    );
    receive(&mut state, device_invite.clone()).unwrap();
    let desktop = device(33);
    let proof = device_secret
        .prove(fixture.workforce(), device_invite.id(), desktop.key())
        .unwrap();
    let bound = state
        .builder(desktop.key(), Actor::Principal(hopper.key()), 2_004)
        .unwrap()
        .depending_on(device_invite.id())
        .sign(
            &desktop,
            EventBody::DeviceBound(DeviceBound {
                invite: device_invite.id(),
                proof,
            }),
        )
        .unwrap();
    assert_eq!(receive(&mut state, bound), Ok(Disposition::Applied));
    assert_eq!(state.principal_of(&desktop.key()), Some(hopper.key()));
}

#[test]
fn a_join_that_arrives_before_its_invite_waits_for_it() {
    let fixture = Fixture::new(1);
    let (state, invite, secret) = invited(&fixture, "hopper");
    let hopper = principal(30);
    let laptop = device(31);
    let joined = fixture.join_member(&state, &laptop, &hopper, &invite, &secret, 2_001);
    let mut joined_state = state.clone();
    receive(&mut joined_state, joined.clone()).unwrap();
    let item = author(
        &joined_state,
        &laptop,
        &hopper,
        2_002,
        create("task", "early"),
    );

    let mut late = fixture.state();
    assert_eq!(receive(&mut late, item.clone()), Ok(Disposition::Pending));
    assert_eq!(receive(&mut late, joined), Ok(Disposition::Pending));
    assert_eq!(receive(&mut late, invite), Ok(Disposition::Applied));
    assert_eq!(late.pending_events().count(), 0);
    assert_eq!(late.principal_of(&laptop.key()), Some(hopper.key()));
    assert!(late.item(item.id().into()).is_some());
}

#[test]
fn one_key_joining_twice_at_once_is_one_member_whatever_the_order() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (first_invite, first_secret) = fixture.member_invite(&state, "hopper", 2_000, 10_000);
    receive(&mut state, first_invite.clone()).unwrap();
    let (second_invite, second_secret) = fixture.member_invite(&state, "grace2", 2_001, 10_000);
    receive(&mut state, second_invite.clone()).unwrap();
    let hopper = principal(30);
    let (laptop, desktop) = (device(31), device(32));
    let joins = [
        fixture.join_member(
            &state,
            &laptop,
            &hopper,
            &first_invite,
            &first_secret,
            2_002,
        ),
        fixture.join_member(
            &state,
            &desktop,
            &hopper,
            &second_invite,
            &second_secret,
            2_002,
        ),
    ];

    let fold = |order: [&Event; 2]| {
        let mut folded = state.clone();
        for join in order {
            assert_eq!(receive(&mut folded, join.clone()), Ok(Disposition::Applied));
        }
        folded
    };
    let forwards = fold([&joins[0], &joins[1]]);
    let backwards = fold([&joins[1], &joins[0]]);
    assert_eq!(forwards, backwards);

    let first = joins
        .iter()
        .min_by_key(|join| (join.content.hlc, join.id()))
        .unwrap();
    let EventBody::MemberJoined(MemberJoined { invite, .. }) = &first.content.body else {
        unreachable!()
    };
    let handle = if *invite == first_invite.id() {
        "hopper"
    } else {
        "grace2"
    };
    let member = forwards.member(&hopper.key()).unwrap();
    assert_eq!(member.handle.as_str(), handle);
    assert_eq!(
        member.devices,
        [laptop.key(), desktop.key()].into_iter().collect()
    );
    assert!(!forwards.shares_handle(&hopper.key()));
}

#[test]
fn two_members_with_one_handle_are_flagged_and_a_mention_of_it_names_neither() {
    let fixture = Fixture::new(1);
    let (state, invite, secret) = invited(&fixture, "hopper");
    let (hopper, impostor) = (principal(30), principal(40));
    let joins = [
        fixture.join_member(&state, &device(31), &hopper, &invite, &secret, 2_001),
        fixture.join_member(&state, &device(41), &impostor, &invite, &secret, 2_001),
    ];
    let mut folded = state.clone();
    for join in joins {
        assert_eq!(receive(&mut folded, join), Ok(Disposition::Applied));
    }

    assert!(folded.shares_handle(&hopper.key()));
    assert!(folded.shares_handle(&impostor.key()));
    assert!(!folded.shares_handle(&fixture.founder.key()));
    assert_eq!(folded.mention(&mention("hopper")), None);
    assert_eq!(folded.member_by_handle("hopper"), None);
    assert_eq!(
        folded.mention(&mention("ada")),
        Some(MentionTarget::Principal(fixture.founder.key()))
    );
}

#[test]
fn joins_that_do_not_redeem_a_member_invite_for_a_new_key_are_refused() {
    let fixture = Fixture::new(1);
    let (mut state, invite, secret) = invited(&fixture, "hopper");
    let hopper = principal(30);
    let laptop = device(31);
    let join = |state: &State, joiner: &DeviceSigner, principal: &PrincipalSigner| {
        fixture.join_member(state, joiner, principal, &invite, &secret, 2_001)
    };
    let with_body = |event: Event, edit: &dyn Fn(&mut MemberJoined)| {
        let mut content = event.content;
        let EventBody::MemberJoined(joined) = &mut content.body else {
            unreachable!()
        };
        edit(joined);
        Event::sign_content(content, &laptop).unwrap()
    };

    // A device invite redeemed as a member invite, and the other way round.
    let (device_invite, device_secret) = fixture.invite(&state, 2_000, 10_000);
    receive(&mut state, device_invite.clone()).unwrap();
    let joins_by_device_invite = fixture.join_member(
        &state,
        &laptop,
        &hopper,
        &device_invite,
        &device_secret,
        2_001,
    );
    assert_eq!(
        receive(&mut state.clone(), joins_by_device_invite),
        Err(Invalid::InviteOfAnotherKind(device_invite.id()))
    );
    let bound_by_member_invite = fixture.bind(&state, &laptop, &invite, &secret, 2_001);
    assert_eq!(
        receive(&mut state.clone(), bound_by_member_invite),
        Err(Invalid::InviteOfAnotherKind(invite.id()))
    );

    // The new member accepted for another device, or for another workforce.
    let for_another_device = with_body(join(&state, &laptop, &hopper), &|joined| {
        joined.accepted = Signed::sign(
            &hopper,
            Some(fixture.workforce()),
            crate::event::MemberAccepted {
                invite: invite.id(),
                device: device(32).key(),
            },
        )
        .unwrap();
    });
    assert_eq!(
        receive(&mut state.clone(), for_another_device),
        Err(Invalid::AcceptedForAnotherJoin)
    );
    let elsewhere = WorkforceId::from(crate::id::EventId::of(b"elsewhere"));
    let for_another_workforce = with_body(join(&state, &laptop, &hopper), &|joined| {
        joined.accepted =
            Signed::sign(&hopper, Some(elsewhere), joined.accepted.statement.clone()).unwrap();
    });
    assert_eq!(
        receive(&mut state.clone(), for_another_workforce),
        Err(Invalid::BadPrincipalSignature)
    );

    // Accepted by a principal who is not the actor.
    let by_another = with_body(join(&state, &laptop, &hopper), &|joined| {
        joined.accepted = Signed::sign(
            &principal(40),
            Some(fixture.workforce()),
            joined.accepted.statement.clone(),
        )
        .unwrap();
    });
    assert_eq!(
        receive(&mut state.clone(), by_another),
        Err(Invalid::ActorMismatch)
    );

    // A member of the genesis, and a member who joined before, cannot join.
    assert_eq!(
        receive(&mut state.clone(), join(&state, &laptop, &fixture.member)),
        Err(Invalid::AlreadyAMember(fixture.member.key()))
    );
    let first_join = join(&state, &laptop, &hopper);
    receive(&mut state, first_join).unwrap();
    let (again, again_secret) = fixture.member_invite(&state, "hopper2", 2_002, 10_000);
    receive(&mut state, again.clone()).unwrap();
    let rejoin = fixture.join_member(&state, &device(32), &hopper, &again, &again_secret, 2_003);
    assert_eq!(
        receive(&mut state, rejoin),
        Err(Invalid::AlreadyAMember(hopper.key()))
    );
}

#[test]
fn only_an_owner_invites_a_member() {
    let fixture = Fixture::new(1);
    let state = fixture.state();
    let (invite, _) = fixture.member_invite(&state, "hopper", 2_000, 10_000);
    let EventBody::InviteCreated(signed) = &invite.content.body else {
        unreachable!()
    };
    let by_member = EventBody::InviteCreated(
        Signed::sign(
            &fixture.member,
            Some(fixture.workforce()),
            signed.statement.clone(),
        )
        .unwrap(),
    );
    let grace = Actor::Principal(fixture.member.key());
    assert_eq!(
        state.check_actor(fixture.member_device.key(), &grace, &by_member),
        Err(PolicyViolation::MemberInviteByNonOwner)
    );
    let event = author(
        &state,
        &fixture.member_device,
        &fixture.member,
        2_001,
        by_member,
    );
    assert_eq!(
        receive(&mut state.clone(), event),
        Err(Invalid::NotOwner(fixture.member.key()))
    );
    assert_eq!(
        state.check_actor(
            fixture.devices[0].key(),
            &fixture.founder_actor(),
            &invite.content.body
        ),
        Ok(())
    );
}

#[test]
fn a_member_invite_needs_a_handle_no_member_or_open_member_invite_has() {
    let fixture = Fixture::new(1);
    let (mut state, invite, secret) = invited(&fixture, "hopper");
    let base = state.clone();
    let body = |handle: &str| {
        fixture
            .member_invite(&base, handle, 2_001, 20_000)
            .0
            .content
            .body
    };
    let taken = |handle: &str| {
        Err(PolicyViolation::HandleTaken(
            crate::name::Handle::new(handle).unwrap(),
        ))
    };
    assert_eq!(
        state.check_member_invite(&body("grace"), 2_001),
        taken("grace")
    );
    assert_eq!(
        state.check_member_invite(&body("hopper"), 2_001),
        taken("hopper")
    );
    assert_eq!(state.check_member_invite(&body("lovelace"), 2_001), Ok(()));
    // The invite for `hopper` expires at 10_000.
    assert_eq!(state.check_member_invite(&body("hopper"), 10_000), Ok(()));

    let joined = fixture.join_member(&state, &device(31), &principal(30), &invite, &secret, 2_001);
    receive(&mut state, joined).unwrap();
    assert_eq!(
        state.check_member_invite(&body("hopper"), 10_000),
        taken("hopper")
    );
}
