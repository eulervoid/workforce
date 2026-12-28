//! A member goes on with a new principal key, and a removed device joins again (SPEC §5).

use super::owners::{Owners, in_every_order, refused};
use super::removals::{Peer, device, sorted};
use crate::event::{Event, EventBody};
use crate::id::{ItemId, TaskId};
use crate::identity::{Actor, AgentId, DeviceSigner, InviteSigner, PrincipalSigner, Role};
use crate::inbox::Waiting;
use crate::invite::JoinRefusal;
use crate::item::TaskState;
use crate::name::AgentName;
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

fn principal(seed: u8) -> PrincipalSigner {
    PrincipalSigner::from_bytes(&[seed; 32]).unwrap()
}

impl Owners {
    /// The founder removes hopper's key and writes an invite that replaces it.
    fn replaces_hopper(&self, peer: &mut Peer, now_ms: u64) -> (Event, InviteSigner) {
        let (laptop, founder) = (&self.fixture.devices[0], &self.fixture.founder);
        let workforce = self.fixture.workforce();
        let removal = member_removal(founder, workforce, laptop.key(), self.hopper.key());
        peer.write(laptop, founder, now_ms, removal);
        self.invites_successor(peer, now_ms + 1, &self.hopper)
    }

    fn invites_successor(
        &self,
        peer: &mut Peer,
        now_ms: u64,
        replaced: &PrincipalSigner,
    ) -> (Event, InviteSigner) {
        let (laptop, founder) = (&self.fixture.devices[0], &self.fixture.founder);
        let seed = [(now_ms % 251) as u8; 32];
        let (body, secret) = replacement_invited_by(&peer.state, founder, replaced.key(), seed);
        assert_eq!(peer.state.check_member_invite(&body, now_ms), Ok(()));
        (peer.write(laptop, founder, now_ms, body), secret)
    }

    fn joins(
        &self,
        peer: &mut Peer,
        now_ms: u64,
        joiner: &DeviceSigner,
        principal: &PrincipalSigner,
        (invite, secret): &(Event, InviteSigner),
    ) -> Event {
        let joined =
            (self.fixture).join_member(&peer.state, joiner, principal, invite, secret, now_ms);
        peer.applies(&joined);
        joined
    }

    /// Whether whoever serves a join lets `joiner` in with `invite`.
    fn lets_join(
        &self,
        peer: &Peer,
        joiner: &DeviceSigner,
        (invite, secret): &(Event, InviteSigner),
    ) -> Result<(), JoinRefusal> {
        let proof = (secret.prove(self.fixture.workforce(), invite.id(), joiner.key())).unwrap();
        (peer.state).check_join(&invite.id(), joiner.key(), &proof, 4_000)
    }

    fn invites_device(
        &self,
        peer: &mut Peer,
        now_ms: u64,
        on: &DeviceSigner,
        principal: &PrincipalSigner,
    ) -> (Event, InviteSigner) {
        let seed = [(now_ms % 251) as u8; 32];
        let (body, secret) = device_invited_by(&peer.state, principal, seed);
        (peer.write(on, principal, now_ms, body), secret)
    }
}

fn waiting(peer: &Peer, principal: &PrincipalSigner) -> (usize, usize, usize) {
    let inbox = peer.state.inbox(principal.key());
    let count = |matches: fn(&Waiting) -> bool| {
        (inbox.iter())
            .filter(|entry| matches(&entry.waiting))
            .count()
    };
    (
        count(|waiting| matches!(waiting, Waiting::Blocker { .. })),
        count(|waiting| matches!(waiting, Waiting::Mention { .. })),
        count(|waiting| matches!(waiting, Waiting::Draft)),
    )
}

#[test]
fn the_new_key_takes_over_the_handle_and_what_waited_on_the_old_one() {
    let owners = Owners::members();
    let (fixture, hopper, hoppers) = (&owners.fixture, &owners.hopper, &owners.hoppers);
    let (founder, laptop) = (&fixture.founder, &fixture.devices[0]);
    let mut peer = owners.base.clone();
    let task: TaskId = peer
        .write(laptop, founder, 2_100, create("work"))
        .id()
        .into();
    let read: ItemId = peer
        .write(laptop, founder, 2_101, create("read"))
        .id()
        .into();
    peer.write(hoppers, hopper, 2_102, define_agent("coder"));
    let session = peer.write(hoppers, hopper, 2_103, start_session("coder", task));
    let coder = |key: &PrincipalSigner| AgentId {
        principal: key.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let by_coder = Actor::Agent {
        agent: coder(hopper),
        session: session.id().into(),
    };
    let draft = create_in("a draft", TaskState::Draft);
    peer.write_as(hoppers, by_coder, 2_104, draft);
    peer.write(laptop, founder, 2_105, blocker(task, "@hopper which one?"));
    let mention = peer.write(laptop, founder, 2_106, comment(read, "@hopper look"));
    peer.write(laptop, founder, 2_107, comment(task, "@hopper and here"));
    let marked = mentions_read(read, mention.id().into());
    peer.write(hoppers, hopper, 2_108, marked);
    let before = waiting(&peer, hopper);
    assert_eq!(before, (1, 1, 1));

    let code = owners.replaces_hopper(&mut peer, 3_000);
    // Until they join, the owners stand in.
    assert_eq!(waiting(&peer, founder).0, 1);
    let new = principal(90);
    owners.joins(&mut peer, 3_002, &device(91), &new, &code);

    let state = &peer.state;
    assert_eq!(state.member_by_handle("hopper"), Some(new.key()));
    assert_eq!(state.member(&hopper.key()), state.member(&new.key()));
    assert_eq!(state.former_members().count(), 0);
    let replaced: Vec<_> = (state.replaced_keys(new.key()))
        .map(|(key, removal)| (key, removal.by()))
        .collect();
    assert_eq!(replaced, [(hopper.key(), founder.key())]);
    assert_eq!(waiting(&peer, &new), before);
    assert_eq!(waiting(&peer, founder).0, 0);
    let session = state.session(session.id().into()).unwrap();
    assert_eq!(*session.agent(), coder(&new));
    assert!(!session.is_live());

    // As they join, they define the agents of the old key again.
    let to_define = state.agents_to_take_over(code.0.id(), new.key());
    let names: Vec<_> = to_define.iter().map(|agent| agent.name.as_str()).collect();
    assert_eq!(names, ["coder"]);
    for agent in to_define {
        peer.write(&device(91), &new, 3_003, EventBody::AgentDefined(agent));
    }
    let state = &peer.state;
    assert!(state.agents_to_take_over(code.0.id(), new.key()).is_empty());
    let agents: Vec<_> = state.agents().map(|(id, _)| id.clone()).collect();
    assert_eq!(agents, [coder(&new)]);
    assert_eq!(state.agent_history(&coder(&new), &peer.log).len(), 2);
    peer.write(&device(91), &new, 3_004, start_session("coder", task));
}

#[test]
fn only_a_removed_key_is_replaced_and_only_by_an_owner() {
    let owners = Owners::members();
    let (fixture, hopper) = (&owners.fixture, &owners.hopper);
    let (founder, laptop) = (&fixture.founder, &fixture.devices[0]);
    let mut peer = owners.base.clone();
    let (body, _) = replacement_invited_by(&peer.state, founder, hopper.key(), [9; 32]);
    assert_eq!(
        peer.state.check_member_invite(&body, 3_000),
        Err(PolicyViolation::ReplacesKeyInUse("@hopper".into()))
    );
    let written = (peer.state)
        .builder(laptop.key(), fixture.founder_actor(), 3_000)
        .unwrap()
        .sign(laptop, body)
        .unwrap();
    assert_eq!(
        peer.clone().receive(&written),
        Err(Invalid::ReplacesKeyInUse(hopper.key()))
    );

    let code = owners.replaces_hopper(&mut peer, 3_001);
    let (grace, phone) = (&fixture.member, &fixture.member_device);
    let (by_grace, _) = replacement_invited_by(&peer.state, grace, hopper.key(), [8; 32]);
    assert_eq!(
        refused(&peer, phone, grace, 3_003, by_grace),
        (
            PolicyViolation::OwnersOnly("replaces a member's key"),
            Invalid::NotOwner(grace.key())
        )
    );
    let (again, _) = replacement_invited_by(&peer.state, founder, hopper.key(), [8; 32]);
    let is_taken = |peer: &Peer, now_ms| {
        matches!(
            peer.state.check_member_invite(&again, now_ms),
            Err(PolicyViolation::HandleTaken(_))
        )
    };
    assert!(is_taken(&peer, 3_004), "an invite is open");
    assert!(!is_taken(&peer, 100_000), "it has expired");
    owners.joins(&mut peer, 3_005, &device(91), &principal(90), &code);
    assert!(is_taken(&peer, 100_000), "the key is replaced");
}

#[test]
fn the_old_key_may_do_nothing_and_the_role_of_an_owner_stays_with_it() {
    let owners = Owners::new();
    let (fixture, hopper, hoppers) = (&owners.fixture, &owners.hopper, &owners.hoppers);
    let mut peer = owners.base.clone();
    let mut stolen = peer.clone();
    let code = owners.replaces_hopper(&mut peer, 3_000);
    let new = principal(90);
    owners.joins(&mut peer, 3_002, &device(91), &new, &code);
    assert_eq!(peer.state.role_of(&new.key()), Some(Role::Member));
    owners.add(&mut peer, 3_003, new.key());
    assert_eq!(peer.state.role_of(&new.key()), Some(Role::Owner));
    assert_eq!(peer.state.role_of(&hopper.key()), None);

    // Whoever has the old key writes on, and brings in a machine of their own.
    let body = renamed_by(&stolen.state, hoppers.key(), hopper, 2_500, "stolen");
    let renamed = stolen.write(hoppers, hopper, 2_500, body);
    let invite = owners.invites_device(&mut stolen, 2_501, hoppers, hopper);
    let thief = device(95);
    let bound = bound_by(&stolen.state, &thief, hopper, &invite.0, &invite.1, 2_502);
    stolen.applies(&bound);
    let late = stolen.write(&thief, hopper, 2_503, create("late"));
    let end = in_every_order(&owners.base, &[&peer, &stolen]);
    assert_eq!(end.void(hoppers.key()), sorted(&[&renamed, &invite.0]));
    assert_eq!(end.void(thief.key()), sorted(&[&bound, &late]));
    assert_eq!(end.state.name(), Some("demo"));
    assert!(end.state.is_removed(thief.key()));
    assert_eq!(end.state.member_by_handle("hopper"), Some(new.key()));
    assert_eq!(
        owners.lets_join(&end, &device(96), &invite),
        Err(JoinRefusal::Withdrawn)
    );
    let _ = fixture;
}

#[test]
fn a_key_is_replaced_again_and_a_leaked_invite_passes_to_who_stays() {
    let owners = Owners::members();
    let (fixture, hopper) = (&owners.fixture, &owners.hopper);
    let (founder, laptop) = (&fixture.founder, &fixture.devices[0]);
    let mut peer = owners.base.clone();
    let code = owners.replaces_hopper(&mut peer, 3_000);
    // Redeemed twice, where neither had heard of the other.
    let (thief, second) = (principal(90), principal(92));
    let mut elsewhere = peer.clone();
    owners.joins(&mut peer, 3_002, &device(91), &thief, &code);
    owners.joins(&mut elsewhere, 3_003, &device(93), &second, &code);
    let mut peer = in_every_order(&owners.base, &[&peer, &elsewhere]);
    let successor = |peer: &Peer| peer.state.canonical(&hopper.key());
    assert_eq!(successor(&peer), thief.key(), "the earliest join");
    assert!(peer.state.shares_handle(&second.key()));

    let remove = |peer: &mut Peer, now_ms, key: &PrincipalSigner| {
        let removal = member_removal(founder, fixture.workforce(), laptop.key(), key.key());
        peer.write(laptop, founder, now_ms, removal);
    };
    remove(&mut peer, 3_004, &thief);
    assert_eq!(successor(&peer), second.key());

    remove(&mut peer, 3_005, &second);
    assert_eq!(peer.state.member(&hopper.key()), None);
    let code = owners.invites_successor(&mut peer, 3_006, &second);
    let third = principal(94);
    owners.joins(&mut peer, 3_007, &device(95), &third, &code);
    assert_eq!(successor(&peer), third.key());
    assert_eq!(peer.state.member_by_handle("hopper"), Some(third.key()));
}

#[test]
fn a_removed_device_joins_again_with_an_invite_made_after_its_removal() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let founder = &fixture.founder;
    let [keeper, lost] = &fixture.devices[..] else {
        unreachable!()
    };
    let mut here = owners.base.clone();
    let prepared = owners.invites_device(&mut here, 2_100, keeper, founder);
    let mut there = here.clone();
    let late = there.write(lost, founder, 2_500, create("late"));
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    assert_eq!(
        owners.lets_join(&here, lost, &prepared),
        Err(JoinRefusal::Removed),
        "it was made before the removal"
    );
    // A join with it is void, as all that follows it.
    let mut around = there.clone();
    let (invite, secret) = &prepared;
    let bound = bound_by(&around.state, lost, founder, invite, secret, 2_600);
    around.applies(&bound);
    let after = around.write(lost, founder, 2_601, create("after"));
    let end = in_every_order(&owners.base, &[&here, &around]);
    assert_eq!(end.void(lost.key()), sorted(&[&late, &bound, &after]));
    assert!(end.state.is_removed(lost.key()));

    let code = owners.invites_device(&mut here, 3_001, keeper, founder);
    assert_eq!(owners.lets_join(&here, lost, &code), Ok(()));
    // It brings what it had written, which stays void, and goes on in the same feed.
    there.sync(&here);
    let again = bound_by(&there.state, lost, founder, &code.0, &code.1, 3_002);
    let check = (there.state).check_actor(
        lost.key(),
        &fixture.founder_actor(),
        &again.content.body.clone(),
    );
    assert_eq!(check, Ok(()));
    there.applies(&again);
    there.write(lost, founder, 3_003, create("back"));
    let mut end = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(end.titles(), ["back"]);
    assert_eq!(end.void(lost.key()), [late.id()]);
    assert!(!end.state.is_removed(lost.key()));

    // It can be removed once more, and what it wrote in between still counts.
    let removal = fixture.remove_device(0, lost.key());
    assert_eq!(end.state.check_policy(&removal), Ok(()));
    end.write(keeper, founder, 3_004, removal);
    assert!(end.state.is_removed(lost.key()));
    assert_eq!(end.titles(), ["back"]);
    let too_late = end.write(lost, founder, 3_005, create("too late"));
    assert_eq!(end.void(lost.key()), sorted(&[&late, &too_late]));
}

#[test]
fn a_removal_the_invite_had_not_seen_keeps_the_device_out() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let founder = &fixture.founder;
    let [keeper, other] = &fixture.devices[..] else {
        unreachable!()
    };
    let lost = &owners.hoppers;
    let mut here = owners.base.clone();
    let mut there = here.clone();
    here.write(keeper, founder, 3_000, fixture.remove_device(0, lost.key()));
    let code = owners.invites_device(&mut here, 3_001, keeper, founder);
    there.write(other, founder, 3_000, fixture.remove_device(1, lost.key()));
    let bound = bound_by(&here.state, lost, founder, &code.0, &code.1, 3_002);
    here.applies(&bound);
    assert!(!here.state.is_removed(lost.key()));
    let end = in_every_order(&owners.base, &[&here, &there]);
    assert!(end.state.is_removed(lost.key()));
    assert_eq!(end.void(lost.key()), [bound.id()]);
}

#[test]
fn the_machines_of_the_old_key_join_again_for_the_new_one() {
    let owners = Owners::members();
    let (fixture, hopper, hoppers) = (&owners.fixture, &owners.hopper, &owners.hoppers);
    let mut there = owners.base.clone();
    let invite = owners.invites_device(&mut there, 2_100, hoppers, hopper);
    let server = device(80);
    let bound = bound_by(&there.state, &server, hopper, &invite.0, &invite.1, 2_101);
    there.applies(&bound);
    there.write(&server, hopper, 2_102, create("before"));
    let mut here = there.clone();
    let late = there.write(&server, hopper, 2_103, create("late"));

    let code = owners.replaces_hopper(&mut here, 3_000);
    assert!(here.state.is_removed(server.key()));
    there.sync(&here);
    // They accept on the laptop they had, and invite their server from there.
    assert_eq!(owners.lets_join(&here, hoppers, &code), Ok(()));
    let new = principal(90);
    owners.joins(&mut there, 3_002, hoppers, &new, &code);
    let invite = owners.invites_device(&mut there, 3_003, hoppers, &new);
    assert_eq!(owners.lets_join(&there, &server, &invite), Ok(()));
    let bound = bound_by(&there.state, &server, &new, &invite.0, &invite.1, 3_004);
    there.applies(&bound);
    there.write(&server, &new, 3_005, create("after"));

    let end = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(end.titles(), ["after", "before"]);
    assert_eq!(end.void(server.key()), [late.id()]);
    for machine in [hoppers, &server] {
        assert_eq!(end.state.principal_of(&machine.key()), Some(new.key()));
        assert!(!end.state.is_removed(machine.key()));
    }
    let member = end.state.member(&new.key()).unwrap();
    assert_eq!(member.devices, [hoppers.key(), server.key()].into());
    // It no longer writes as the old key.
    let as_the_old = (end.state)
        .builder(server.key(), Actor::Principal(hopper.key()), 3_006)
        .unwrap()
        .sign(&server, create("as the old key"))
        .unwrap();
    assert_eq!(
        end.clone().receive(&as_the_old),
        Err(Invalid::ActorMismatch)
    );
    let _ = fixture;
}

#[test]
fn a_fork_knows_who_replaced_whom_in_its_history() {
    let owners = Owners::members();
    let (fixture, hopper, hoppers) = (&owners.fixture, &owners.hopper, &owners.hoppers);
    let mut peer = owners.base.clone();
    peer.write(hoppers, hopper, 2_100, create("by the old key"));
    let code = owners.replaces_hopper(&mut peer, 3_000);
    let new = principal(90);
    owners.joins(&mut peer, 3_002, &device(91), &new, &code);
    // The fork leaves both keys out, and names them by the handle all the same.
    let genesis = fixture.fork(&peer.state, &fixture.founder, 5_000);
    let mut fork = Peer::empty();
    fork.applies(&genesis);
    for event in peer.log.iter().rev() {
        fork.receive(event).unwrap();
    }
    assert!(!fork.state.history_incomplete());
    for key in [hopper, &new] {
        assert_eq!(fork.state.principal_label(&key.key()), "@hopper");
    }
}
