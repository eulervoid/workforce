//! Owners beside the founder, and what is void of what was written as one (SPEC §5 and §6).

use super::removals::{Peer, device, sorted};
use crate::event::{Event, EventBody};
use crate::id::EventId;
use crate::identity::{Actor, DeviceKey, DeviceSigner, PrincipalKey, PrincipalSigner, Role};
use crate::invite::JoinRefusal;
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

/// `@ada`, the founder, with two devices, and the owners `@grace` and `@hopper`.
pub(super) struct Owners {
    pub(super) fixture: Fixture,
    pub(super) hopper: PrincipalSigner,
    pub(super) hoppers: DeviceSigner,
    /// What everybody has seen.
    pub(super) base: Peer,
}

impl Owners {
    pub(super) fn new() -> Self {
        let mut owners = Self::members();
        for (now_ms, principal) in [
            (2_010, owners.fixture.member.key()),
            (2_011, owners.hopper.key()),
        ] {
            owners.base = owners.with_owner(&owners.base, now_ms, principal);
        }
        owners
    }

    /// The same, before the founder made them owners.
    pub(super) fn members() -> Self {
        let fixture = Fixture::new(2);
        let hopper = PrincipalSigner::from_bytes(&[70; 32]).unwrap();
        let hoppers = device(71);
        let mut base = Peer::new(&fixture);
        let (invite, secret) = fixture.member_invite(&base.state, "hopper", 2_000, 99_000);
        base.applies(&invite);
        let joined = fixture.join_member(&base.state, &hoppers, &hopper, &invite, &secret, 2_001);
        base.applies(&joined);
        Self {
            fixture,
            hopper,
            hoppers,
            base,
        }
    }

    pub(super) fn with_owner(&self, peer: &Peer, now_ms: u64, principal: PrincipalKey) -> Peer {
        let mut peer = peer.clone();
        self.add(&mut peer, now_ms, principal);
        peer
    }

    pub(super) fn add(&self, peer: &mut Peer, now_ms: u64, principal: PrincipalKey) -> Event {
        let (device, founder) = (&self.fixture.devices[0], &self.fixture.founder);
        let body = owner_added(&peer.state, device.key(), founder, now_ms, principal);
        peer.write(device, founder, now_ms, body)
    }

    pub(super) fn remove(&self, peer: &mut Peer, now_ms: u64, principal: PrincipalKey) -> Event {
        let (device, founder) = (&self.fixture.devices[0], &self.fixture.founder);
        let body = owner_removed(&peer.state, device.key(), founder, now_ms, principal);
        peer.write(device, founder, now_ms, body)
    }

    /// Grace writes `body` on her device.
    pub(super) fn grace(&self, peer: &mut Peer, now_ms: u64, body: EventBody) -> Event {
        peer.write(
            &self.fixture.member_device,
            &self.fixture.member,
            now_ms,
            body,
        )
    }

    pub(super) fn renames(&self, peer: &mut Peer, now_ms: u64, name: &str) -> Event {
        let (device, grace) = (&self.fixture.member_device, &self.fixture.member);
        let body = renamed_by(&peer.state, device.key(), grace, now_ms, name);
        self.grace(peer, now_ms, body)
    }

    fn removal_by_grace(&self, device: DeviceKey) -> EventBody {
        removal(
            &self.fixture.member,
            self.fixture.workforce(),
            self.fixture.member_device.key(),
            device,
        )
    }

    pub(super) fn roles(&self, peer: &Peer) -> [Option<Role>; 3] {
        [&self.fixture.founder, &self.fixture.member, &self.hopper]
            .map(|principal| peer.state.role_of(&principal.key()))
    }
}

/// Peers that take in the events of `sides` in every order end in the same state, which is returned.
pub(super) fn in_every_order(base: &Peer, sides: &[&Peer]) -> Peer {
    fn merged(peer: Peer, left: &[&Peer], results: &mut Vec<Peer>) {
        if left.is_empty() {
            results.push(peer);
            return;
        }
        for (index, side) in left.iter().enumerate() {
            let mut next = peer.clone();
            next.sync(side);
            let mut rest = left.to_vec();
            rest.remove(index);
            merged(next, &rest, results);
        }
    }
    let mut results = Vec::new();
    merged(base.clone(), sides, &mut results);
    let first = results.pop().expect("there is an order");
    for other in &results {
        assert_eq!(other.state, first.state);
    }
    first
}

/// What the author is told, and what a peer says to the event of who wrote it all the same.
pub(super) fn refused(
    peer: &Peer,
    device: &DeviceSigner,
    principal: &PrincipalSigner,
    now_ms: u64,
    body: EventBody,
) -> (PolicyViolation, Invalid) {
    let authoring = peer
        .state
        .check_policy(&body)
        .expect_err("the author is told");
    let event = (peer.state)
        .builder(device.key(), Actor::Principal(principal.key()), now_ms)
        .unwrap()
        .sign(device, body)
        .unwrap();
    let admission = peer.clone().receive(&event).expect_err("it is refused");
    (authoring, admission)
}

#[test]
fn an_owner_sets_the_policy_renames_invites_and_removes_the_device_of_a_member() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let (grace, phone) = (&fixture.member, &fixture.member_device);
    let mut peer = owners.base.clone();
    assert_eq!(
        owners.roles(&peer),
        [Some(Role::Founder), Some(Role::Member), Some(Role::Member)]
    );
    let rename = renamed_by(&peer.state, phone.key(), grace, 3_000, "by a member");
    assert_eq!(
        refused(&peer, phone, grace, 3_000, rename),
        (
            PolicyViolation::OwnersOnly("renames the workforce"),
            Invalid::NotOwner(grace.key())
        )
    );

    owners.add(&mut peer, 3_001, grace.key());
    assert_eq!(owners.roles(&peer)[1], Some(Role::Owner));
    owners.renames(&mut peer, 3_002, "by an owner");
    let (invite, _) = member_invited_by(&peer.state, grace, "lovelace", [9; 32]);
    assert_eq!(peer.state.check_policy(&invite), Ok(()));
    let invite = owners.grace(&mut peer, 3_003, invite);
    let body = owners.removal_by_grace(owners.hoppers.key());
    assert_eq!(peer.state.check_policy(&body), Ok(()));
    owners.grace(&mut peer, 3_004, body);

    assert_eq!(peer.state.name(), Some("by an owner"));
    assert!(peer.state.invite(&invite.id()).is_some());
    let removal = peer.state.removal_of(owners.hoppers.key()).unwrap();
    assert_eq!(removal.by(), grace.key());
    assert!(peer.void(phone.key()).is_empty());
}

#[test]
fn only_the_founder_adds_and_removes_owners_and_nobody_removes_the_founder() {
    let owners = Owners::new();
    let (fixture, peer) = (&owners.fixture, &owners.base);
    let (founder, grace) = (&fixture.founder, &fixture.member);
    let (desk, phone) = (&fixture.devices[0], &fixture.member_device);

    let gone = owner_removed(&peer.state, phone.key(), grace, 3_000, owners.hopper.key());
    assert_eq!(
        refused(peer, phone, grace, 3_000, gone),
        (
            PolicyViolation::FounderOnly,
            Invalid::NotFounder(grace.key())
        )
    );
    let added = owner_added(&peer.state, phone.key(), grace, 3_000, owners.hopper.key());
    assert_eq!(
        refused(peer, phone, grace, 3_000, added),
        (
            PolicyViolation::FounderOnly,
            Invalid::NotFounder(grace.key())
        )
    );
    let laptop = fixture.devices[1].key();
    assert_eq!(
        refused(peer, phone, grace, 3_000, owners.removal_by_grace(laptop)),
        (
            PolicyViolation::RemovesDeviceOfOwner(laptop),
            Invalid::RemovesDeviceOfFounder(laptop)
        )
    );
    for body in [
        owner_added(&peer.state, desk.key(), founder, 3_000, founder.key()),
        owner_removed(&peer.state, desk.key(), founder, 3_000, founder.key()),
    ] {
        assert_eq!(
            refused(peer, desk, founder, 3_000, body),
            (
                PolicyViolation::ChangesRoleOfFounder,
                Invalid::ChangesRoleOfFounder
            )
        );
    }
    let stranger = PrincipalSigner::from_bytes(&[90; 32]).unwrap().key();
    let body = owner_added(&peer.state, desk.key(), founder, 3_000, stranger);
    assert_eq!(
        refused(peer, desk, founder, 3_000, body),
        (
            PolicyViolation::NotAMember(stranger),
            Invalid::NotAMember(stranger)
        )
    );
    let never = Owners::members();
    let body = owner_removed(&never.base.state, desk.key(), founder, 3_000, grace.key());
    assert_eq!(
        refused(&never.base, desk, founder, 3_000, body),
        (
            PolicyViolation::NotAnOwner(grace.key()),
            Invalid::NotOwner(grace.key())
        )
    );
    let again = owner_added(&peer.state, desk.key(), founder, 3_000, grace.key());
    assert_eq!(
        peer.state.check_policy(&again),
        Err(PolicyViolation::AlreadyOwner(grace.key()))
    );
}

#[test]
fn an_agent_of_the_founder_adds_and_removes_no_owner() {
    let owners = Owners::new();
    let (fixture, mut peer) = (&owners.fixture, owners.base.clone());
    let (desk, founder) = (&fixture.devices[0], &fixture.founder);
    peer.write(desk, founder, 3_000, define_agent("coder"));
    let task = peer.write(desk, founder, 3_001, create("work"));
    let started = peer.write(
        desk,
        founder,
        3_002,
        start_session("coder", task.id().into()),
    );
    let agent = fixture.agent_actor("coder", started.id().into());
    let grace = fixture.member.key();
    for (body, name) in [
        (
            owner_added(&peer.state, desk.key(), founder, 3_003, grace),
            "OwnerAdded",
        ),
        (
            owner_removed(&peer.state, desk.key(), founder, 3_003, grace),
            "OwnerRemoved",
        ),
    ] {
        assert_eq!(
            peer.state.check_actor(desk.key(), &agent, &body),
            Err(PolicyViolation::AgentCannotWrite(name))
        );
    }
}

#[test]
fn an_old_statement_is_not_written_into_another_event() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let (founder, grace) = (&fixture.founder, fixture.member.key());
    let [desk, laptop] = &fixture.devices[..] else {
        unreachable!()
    };
    let mut peer = owners.base.clone();
    let removed = owners.remove(&mut peer, 3_000, grace);
    let added = owners.add(&mut peer, 3_001, grace);
    let rewritten = |peer: &Peer, by: &DeviceSigner, now_ms, old: &Event| {
        let actor = Actor::Principal(founder.key());
        let builder = peer.state.builder(by.key(), actor, now_ms).unwrap();
        let event = builder.sign(by, old.content.body.clone()).unwrap();
        peer.clone().receive(&event)
    };
    for old in [&removed, &added] {
        assert!(matches!(
            rewritten(&peer, desk, 3_002, old),
            Err(Invalid::SignedForAnotherEvent(_))
        ));
    }
    // At the time it was signed for, by a device that had seen less.
    let wall_ms = removed.content.hlc.wall_ms();
    assert_eq!(
        rewritten(&owners.base, laptop, wall_ms, &removed),
        Err(Invalid::SignedForAnotherDevice)
    );
}

#[test]
fn what_an_owner_wrote_as_one_is_void_where_the_removal_had_not_seen_it() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let grace = fixture.member.key();
    let mut there = owners.base.clone();
    let seen_policy = there.state.policy().unwrap().source.clone() + "\n# seen\n";
    let signed_policy = |peer: &Peer, now_ms: u64, source: &str| {
        let phone = fixture.member_device.key();
        policy_set_by(&peer.state, phone, &fixture.member, now_ms, source)
    };
    let body = signed_policy(&there, 3_000, &seen_policy);
    owners.grace(&mut there, 3_000, body);
    owners.renames(&mut there, 3_001, "seen");
    let mut here = there.clone();

    // A clock behind that of the removal changes nothing.
    let body = signed_policy(&there, 3_002, &format!("{seen_policy}# void\n"));
    let policy = owners.grace(&mut there, 3_002, body);
    let task = owners.grace(&mut there, 3_003, create("counts"));
    let rename = owners.renames(&mut there, 9_000, "void");
    let (invite, _) = member_invited_by(&there.state, &fixture.member, "mallory", [9; 32]);
    let invite = owners.grace(&mut there, 9_001, invite);
    let body = owners.removal_by_grace(owners.hoppers.key());
    // Hopper is an owner here: the founder takes that back first, and grace has heard of it.
    let mut unowned = owners.base.clone();
    owners.remove(&mut unowned, 2_500, owners.hopper.key());
    there.sync(&unowned);
    let removes = owners.grace(&mut there, 9_002, body);
    owners.grace(&mut there, 9_003, comment(task.id(), "counts too"));
    assert!(there.void(fixture.member_device.key()).is_empty());

    owners.remove(&mut here, 5_000, grace);
    // Another member goes on, and has seen all of what is void.
    let mut elsewhere = there.clone();
    elsewhere.write(&owners.hoppers, &owners.hopper, 9_100, create("by hopper"));

    let result = in_every_order(&owners.base, &[&here, &there, &elsewhere]);
    assert_eq!(
        result.void(fixture.member_device.key()),
        sorted(&[&policy, &rename, &invite, &removes])
    );
    assert_eq!(result.state.name(), Some("seen"));
    assert_eq!(result.state.policy().unwrap().source, seen_policy);
    assert_eq!(result.state.invite(&invite.id()), None);
    assert!(result.state.removal_of(owners.hoppers.key()).is_none());
    assert_eq!(result.titles(), ["by hopper", "counts"]);
    assert_eq!(owners.roles(&result)[1], Some(Role::Member));
    let task = result.state.item(task.id().into()).unwrap();
    assert_eq!(task.comments().len(), 1);

    // Grace, who has heard of it, is told; what another version writes all the same is void.
    let phone = fixture.member_device.key();
    let body = renamed_by(&result.state, phone, &fixture.member, 9_200, "late");
    assert_eq!(
        result.state.check_policy(&body),
        Err(PolicyViolation::OwnersOnly("renames the workforce"))
    );
    let mut after = result.clone();
    let late = owners.grace(&mut after, 9_200, body);
    owners.grace(&mut after, 9_201, create("after it"));
    assert!(after.void(phone).contains(&late.id()));
    assert_eq!(after.state.name(), Some("seen"));
    assert_eq!(after.titles(), ["after it", "by hopper", "counts"]);
}

#[test]
fn an_owner_added_again_writes_as_one_again() {
    let owners = Owners::new();
    let grace = owners.fixture.member.key();
    let mut peer = owners.base.clone();
    let mut unseen = peer.clone();
    let void = owners.renames(&mut unseen, 3_000, "between");
    owners.remove(&mut peer, 3_000, grace);
    owners.add(&mut peer, 3_001, grace);
    owners.renames(&mut peer, 3_002, "again");
    let result = in_every_order(&owners.base, &[&peer, &unseen]);
    assert_eq!(result.state.name(), Some("again"));
    assert_eq!(result.void(owners.fixture.member_device.key()), [void.id()]);
    assert_eq!(owners.roles(&result)[1], Some(Role::Owner));
}

#[test]
fn a_removal_from_the_role_wins_over_an_addition_at_the_same_time() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let (founder, laptop) = (&fixture.founder, &fixture.devices[1]);
    let grace = fixture.member.key();
    let mut here = owners.base.clone();
    let mut there = owners.base.clone();
    owners.remove(&mut here, 3_000, grace);
    // On another device of the founder, which has not heard of the removal.
    let body = owner_added(&there.state, laptop.key(), founder, 4_000, grace);
    there.write(laptop, founder, 4_000, body);
    let rename = owners.renames(&mut there, 4_001, "void");
    let result = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(owners.roles(&result)[1], Some(Role::Member));
    assert_eq!(result.void(fixture.member_device.key()), [rename.id()]);
}

#[test]
fn an_owner_change_by_a_removed_device_of_the_founder_changes_nothing() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let (founder, lost) = (&fixture.founder, &fixture.devices[1]);
    let base = {
        let mut base = owners.base.clone();
        owners.remove(&mut base, 2_900, owners.hopper.key());
        base
    };
    let mut there = base.clone();
    let body = owner_removed(
        &there.state,
        lost.key(),
        founder,
        3_000,
        fixture.member.key(),
    );
    there.write(lost, founder, 3_000, body);
    let body = owner_added(
        &there.state,
        lost.key(),
        founder,
        3_001,
        owners.hopper.key(),
    );
    there.write(lost, founder, 3_001, body);
    let by_hopper = {
        let (hoppers, hopper) = (&owners.hoppers, &owners.hopper);
        let body = renamed_by(&there.state, hoppers.key(), hopper, 3_002, "void");
        there.write(hoppers, hopper, 3_002, body)
    };
    // Grace has heard that she is no owner, which does not count: her rename does.
    let mut by_grace = there.clone();
    owners.renames(&mut by_grace, 3_003, "by grace");
    let mut here = base.clone();
    let body = fixture.remove_device(0, lost.key());
    here.write(&fixture.devices[0], founder, 3_500, body);

    let result = in_every_order(&base, &[&here, &there, &by_grace]);
    assert_eq!(result.state.name(), Some("by grace"));
    assert_eq!(result.void(owners.hoppers.key()), [by_hopper.id()]);
    assert_eq!(result.void(lost.key()).len(), 2);
    assert_eq!(
        owners.roles(&result),
        [Some(Role::Founder), Some(Role::Owner), Some(Role::Member)]
    );
}

#[test]
fn a_void_removal_by_an_owner_removes_nobody() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let base = owners.with_owner(&owners.base, 2_010, fixture.member.key());
    let mut by_grace = base.clone();
    let body = owners.removal_by_grace(owners.hoppers.key());
    owners.grace(&mut by_grace, 3_000, body);
    let mut by_hopper = base.clone();
    by_hopper.write(&owners.hoppers, &owners.hopper, 3_001, create("by hopper"));
    let mut before = by_grace.clone();
    before.sync(&by_hopper);
    assert_eq!(before.titles(), Vec::<&str>::new());

    let mut founders = base.clone();
    owners.remove(&mut founders, 3_002, fixture.member.key());
    let result = in_every_order(&base, &[&by_grace, &by_hopper, &founders]);
    assert_eq!(result.titles(), ["by hopper"]);
    assert!(result.state.removal_of(owners.hoppers.key()).is_none());
    let hopper = result.state.member(&owners.hopper.key()).unwrap();
    assert_eq!(hopper.devices, [owners.hoppers.key()].into());
}

#[test]
fn an_owner_does_not_remove_the_device_of_who_they_know_is_one() {
    let owners = Owners::new();
    let hoppers = owners.hoppers.key();
    let phone = owners.fixture.member_device.key();
    let body = owners.removal_by_grace(hoppers);
    assert_eq!(
        owners.base.state.check_policy(&body),
        Err(PolicyViolation::RemovesDeviceOfOwner(hoppers))
    );
    let mut peer = owners.base.clone();
    let removal = owners.grace(&mut peer, 3_000, body.clone());
    assert_eq!(peer.void(phone), [removal.id()]);
    assert!(peer.state.removal_of(hoppers).is_none());

    // One who had not heard of it removes the device of a member.
    let members = Owners::members();
    let base = members.with_owner(&members.base, 2_010, members.fixture.member.key());
    let mut unaware = base.clone();
    members.grace(&mut unaware, 3_000, body);
    let mut founders = base.clone();
    members.add(&mut founders, 2_500, members.hopper.key());
    let result = in_every_order(&base, &[&unaware, &founders]);
    assert!(result.state.removal_of(hoppers).is_some());
    assert_eq!(members.roles(&result)[2], Some(Role::Owner));
}

#[test]
fn a_member_who_was_an_owner_still_removes_their_own_device() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let (grace, phone) = (&fixture.member, &fixture.member_device);
    let mut there = owners.base.clone();
    let (body, secret) = device_invited_by(&there.state, grace, [8; 32]);
    let invite = owners.grace(&mut there, 3_000, body);
    let tablet = device(80);
    let bound = bound_by(&there.state, &tablet, grace, &invite, &secret, 3_001);
    there.applies(&bound);
    owners.grace(&mut there, 3_002, owners.removal_by_grace(tablet.key()));
    let mut here = owners.base.clone();
    owners.remove(&mut here, 3_003, grace.key());
    let result = in_every_order(&owners.base, &[&here, &there]);
    assert!(result.void(phone.key()).is_empty());
    assert!(result.state.removal_of(tablet.key()).is_some());
}

#[test]
fn nobody_joins_with_a_member_invite_that_is_void() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let grace = &fixture.member;
    let mut there = owners.base.clone();
    let (body, seen_secret) = member_invited_by(&there.state, grace, "seen", [8; 32]);
    let seen = owners.grace(&mut there, 3_000, body);
    let mut here = there.clone();
    let (body, secret) = member_invited_by(&there.state, grace, "mallory", [9; 32]);
    let void = owners.grace(&mut there, 3_001, body);
    let mallory = PrincipalSigner::from_bytes(&[90; 32]).unwrap();
    let mallorys = device(91);
    let joined = fixture.join_member(&there.state, &mallorys, &mallory, &void, &secret, 3_002);
    there.applies(&joined);
    let written = there.write(&mallorys, &mallory, 3_003, create("void"));

    owners.remove(&mut here, 3_004, grace.key());
    // The invite the removal had seen lets its member in also afterwards.
    let newcomer = PrincipalSigner::from_bytes(&[92; 32]).unwrap();
    let laptop = device(93);
    let late = fixture.join_member(&here.state, &laptop, &newcomer, &seen, &seen_secret, 3_005);
    here.applies(&late);

    let result = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(result.void(mallorys.key()), sorted(&[&joined, &written]));
    assert_eq!(result.state.role_of(&mallory.key()), None);
    assert_eq!(result.state.role_of(&newcomer.key()), Some(Role::Member));
    assert_eq!(result.titles(), Vec::<&str>::new());
    let another = device(94);
    let proof = secret
        .prove(fixture.workforce(), void.id(), another.key())
        .unwrap();
    assert_eq!(
        (result.state).check_join(&void.id(), another.key(), &proof, 3_100),
        Err(JoinRefusal::Withdrawn)
    );
}

#[test]
fn a_fork_starts_with_its_founder_as_the_only_owner() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let mut parent = owners.base.clone();
    owners.renames(&mut parent, 3_000, "parent");
    let genesis = fixture.fork(&parent.state, &fixture.founder, 9_000);
    let mut fork = Peer::empty();
    fork.applies(&genesis);
    while fork.state.history_incomplete() {
        let wanted: Vec<EventId> = fork.state.missing_parents().into_iter().collect();
        for event in parent
            .log
            .iter()
            .filter(|event| wanted.contains(&event.id()))
        {
            fork.applies(event);
        }
    }
    let grace = fixture.member.key();
    assert_eq!(fork.state.role_of(&grace), Some(Role::Member));
    owners.add(&mut fork, 9_100, grace);
    assert_eq!(fork.state.role_of(&grace), Some(Role::Owner));
}
