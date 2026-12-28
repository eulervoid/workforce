//! The removal of a member with all their devices, and where what waited on them goes (SPEC §5).

use super::owners::{Owners, in_every_order, refused};
use super::removals::{Peer, device, sorted};
use crate::event::{Event, EventBody};
use crate::id::{CommentId, SessionId, TaskId};
use crate::identity::{Actor, AgentId, PrincipalKey, PrincipalSigner, Role};
use crate::inbox::Waiting;
use crate::invite::JoinRefusal;
use crate::item::{TaskEntry, TaskState};
use crate::name::{AgentName, Handle};
use crate::refs::Mention;
use crate::resolve::MentionTarget;
use crate::session::{AgentRole, EndReason, SessionRole};
use crate::supervision::WaitsOn;
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

impl Owners {
    /// The founder removes `principal`.
    fn founder_removes(&self, peer: &mut Peer, now_ms: u64, principal: PrincipalKey) -> Event {
        let (laptop, founder) = (&self.fixture.devices[0], &self.fixture.founder);
        let workforce = self.fixture.workforce();
        let body = member_removal(founder, workforce, laptop.key(), principal);
        assert_eq!(peer.state.check_policy(&body), Ok(()));
        peer.write(laptop, founder, now_ms, body)
    }

    /// The removal of `principal`, signed by grace for her device to write.
    fn member_removal_by_grace(&self, principal: PrincipalKey) -> EventBody {
        let (phone, grace) = (&self.fixture.member_device, &self.fixture.member);
        member_removal(grace, self.fixture.workforce(), phone.key(), principal)
    }

    fn hopper_writes(&self, peer: &mut Peer, now_ms: u64, body: EventBody) -> Event {
        peer.write(&self.hoppers, &self.hopper, now_ms, body)
    }
}

fn blockers_of(peer: &Peer, principal: &PrincipalSigner) -> Vec<CommentId> {
    (peer.state.inbox(principal.key()).into_iter())
        .filter_map(|entry| match entry.waiting {
            Waiting::Blocker { comment } => Some(comment),
            Waiting::PrincipalReview { .. }
            | Waiting::Recovery { .. }
            | Waiting::Mention { .. }
            | Waiting::Draft => None,
        })
        .collect()
}

fn mentions_of(peer: &Peer, principal: &PrincipalSigner) -> usize {
    (peer.state.inbox(principal.key()).iter())
        .filter(|entry| matches!(entry.waiting, Waiting::Mention { .. }))
        .count()
}

fn state_of(peer: &Peer, task: TaskId) -> TaskState {
    match peer.state.task(task) {
        Some(TaskEntry::Live(live)) => live.state(),
        entry => panic!("a live task, not {entry:?}"),
    }
}

#[test]
fn an_owner_removes_a_member_and_the_founder_an_owner() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let (founder, grace, hopper) = (&fixture.founder, &fixture.member, &owners.hopper);
    let (laptop, phone) = (&fixture.devices[0], &fixture.member_device);
    let workforce = fixture.workforce();
    let mut peer = owners.base.clone();

    let by_a_member = owners.member_removal_by_grace(hopper.key());
    assert_eq!(
        refused(&peer, phone, grace, 3_000, by_a_member.clone()),
        (
            PolicyViolation::OwnersOnly("removes a member"),
            Invalid::NotOwner(grace.key())
        )
    );
    let stranger = PrincipalSigner::from_bytes(&[90; 32]).unwrap().key();
    let of_nobody = member_removal(founder, workforce, laptop.key(), stranger);
    assert_eq!(
        refused(&peer, laptop, founder, 3_000, of_nobody),
        (
            PolicyViolation::NotAMember(stranger),
            Invalid::NotAMember(stranger)
        )
    );
    let of_the_founder = member_removal(founder, workforce, laptop.key(), founder.key());
    assert_eq!(
        refused(&peer, laptop, founder, 3_000, of_the_founder),
        (PolicyViolation::RemovesFounder, Invalid::RemovesFounder)
    );
    // Signed for one device, it is not written by another, which may have seen less.
    let copied = member_removal(founder, workforce, phone.key(), hopper.key());
    let copied = (peer.state)
        .builder(laptop.key(), Actor::Principal(founder.key()), 3_000)
        .unwrap()
        .sign(laptop, copied)
        .unwrap();
    assert_eq!(
        peer.clone().receive(&copied),
        Err(Invalid::SignedForAnotherDevice)
    );

    owners.add(&mut peer, 3_001, grace.key());
    let themselves = owners.member_removal_by_grace(grace.key());
    assert_eq!(
        refused(&peer, phone, grace, 3_002, themselves),
        (
            PolicyViolation::RemovesThemselves,
            Invalid::RemovesThemselves
        )
    );
    assert_eq!(peer.state.check_policy(&by_a_member), Ok(()));
    let removal = owners.grace(&mut peer, 3_003, by_a_member.clone());
    let by = peer.state.removal_of_member(hopper.key()).unwrap();
    assert_eq!((by.by(), by.stamp.id), (grace.key(), removal.id()));
    assert_eq!(peer.state.role_of(&hopper.key()), None);
    assert!(peer.state.is_removed(owners.hoppers.key()));
    let former: Vec<_> = (peer.state.former_members())
        .map(|(principal, member, _)| (*principal, member.handle.as_str()))
        .collect();
    assert_eq!(former, [(hopper.key(), "hopper")]);
    assert_eq!(peer.state.members().count(), 2);
    assert_eq!(
        peer.state.check_policy(&by_a_member),
        Err(PolicyViolation::MemberAlreadyRemoved("@hopper".into()))
    );

    owners.founder_removes(&mut peer, 3_004, grace.key());
    assert_eq!(peer.state.role_of(&grace.key()), None);
}

#[test]
fn an_owner_does_not_remove_who_they_know_is_one() {
    let owners = Owners::new();
    let hopper = owners.hopper.key();
    let body = owners.member_removal_by_grace(hopper);
    assert_eq!(
        owners.base.state.check_policy(&body),
        Err(PolicyViolation::RemovesOwner("@hopper".into()))
    );
    let mut peer = owners.base.clone();
    let removal = owners.grace(&mut peer, 3_000, body);
    assert_eq!(
        peer.void(owners.fixture.member_device.key()),
        [removal.id()]
    );
    assert_eq!(peer.state.role_of(&hopper), Some(Role::Owner));
}

#[test]
fn what_the_member_wrote_on_any_machine_counts_only_as_far_as_the_removal_had_seen_it() {
    let owners = Owners::members();
    let (hopper, laptop) = (&owners.hopper, &owners.hoppers);
    let mut there = owners.base.clone();
    owners.hopper_writes(&mut there, 3_000, define_agent("coder"));
    owners.hopper_writes(&mut there, 3_001, create("seen"));
    let (body, secret) = device_invited_by(&there.state, hopper, [8; 32]);
    let invite = owners.hopper_writes(&mut there, 3_002, body);
    let (body, later_secret) = device_invited_by(&there.state, hopper, [9; 32]);
    let later_invite = owners.hopper_writes(&mut there, 3_003, body);
    let tablet = device(80);
    let bound = bound_by(&there.state, &tablet, hopper, &invite, &secret, 3_004);
    there.applies(&bound);
    there.write(&tablet, hopper, 3_005, create("seen on the tablet"));
    let mut here = there.clone();

    // An older clock does not help, nor does a machine that joins only now.
    let late = owners.hopper_writes(&mut there, 3_006, create("late"));
    let agent = AgentId {
        principal: hopper.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let started = owners.hopper_writes(
        &mut there,
        3_007,
        start_session("coder", TaskId::from(late.id())),
    );
    let by_agent = there.write_as(
        laptop,
        Actor::Agent {
            agent,
            session: started.id().into(),
        },
        3_008,
        create_in("by an agent", TaskState::Draft),
    );
    let on_the_tablet = there.write(&tablet, hopper, 3_009, create("late on the tablet"));
    let desktop = device(81);
    let joined = bound_by(
        &there.state,
        &desktop,
        hopper,
        &later_invite,
        &later_secret,
        3_010,
    );
    there.applies(&joined);
    let on_the_desktop = there.write(&desktop, hopper, 3_011, create("on the desktop"));
    // What the others wrote after it counts.
    owners.grace(&mut there, 3_012, create("by grace"));

    owners.founder_removes(&mut here, 5_000, hopper.key());
    let result = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(result.titles(), ["by grace", "seen", "seen on the tablet"]);
    assert_eq!(
        result.void(laptop.key()),
        sorted(&[&late, &started, &by_agent])
    );
    assert_eq!(result.void(tablet.key()), [on_the_tablet.id()]);
    assert_eq!(
        result.void(desktop.key()),
        sorted(&[&joined, &on_the_desktop])
    );
    // Each machine is refused and shown why, also the one that joined afterwards.
    for machine in [laptop, &tablet, &desktop] {
        assert!(result.state.is_removed(machine.key()));
    }
    assert!(result.state.removals().len() == 1);
}

#[test]
fn nobody_joins_with_an_invite_of_a_removed_member() {
    let owners = Owners::new();
    let fixture = &owners.fixture;
    let hopper = &owners.hopper;
    let mut there = owners.base.clone();
    let mut invited = |now_ms, handle: &str, seed| {
        let (body, secret) = member_invited_by(&there.state, hopper, handle, [seed; 32]);
        (owners.hopper_writes(&mut there, now_ms, body), secret)
    };
    let (used, used_secret) = invited(3_000, "lovelace", 8);
    let (open, open_secret) = invited(3_001, "mallory", 9);
    let lovelace = PrincipalSigner::from_bytes(&[92; 32]).unwrap();
    let lovelaces = device(93);
    let joined = fixture.join_member(
        &there.state,
        &lovelaces,
        &lovelace,
        &used,
        &used_secret,
        3_002,
    );
    there.applies(&joined);

    let mut here = there.clone();
    owners.founder_removes(&mut here, 3_003, hopper.key());
    let mallory = PrincipalSigner::from_bytes(&[90; 32]).unwrap();
    let mallorys = device(91);
    let proof = open_secret
        .prove(fixture.workforce(), open.id(), mallorys.key())
        .unwrap();
    assert_eq!(
        (here.state).check_join(&open.id(), mallorys.key(), &proof, 3_100),
        Err(JoinRefusal::Withdrawn)
    );
    assert!(!here.state.has_open_invite(3_100));

    // One who had not heard of it lets her join, and she invites somebody else.
    let way_in = fixture.join_member(
        &there.state,
        &mallorys,
        &mallory,
        &open,
        &open_secret,
        3_004,
    );
    there.applies(&way_in);
    let (body, secret) = device_invited_by(&there.state, &mallory, [10; 32]);
    let invite = there.write(&mallorys, &mallory, 3_005, body);
    let second = device(94);
    let bound = bound_by(&there.state, &second, &mallory, &invite, &secret, 3_006);
    there.applies(&bound);
    there.write(&second, &mallory, 3_007, create("void"));
    there.write(&lovelaces, &lovelace, 3_008, create("by lovelace"));

    let result = in_every_order(&owners.base, &[&here, &there]);
    assert_eq!(result.state.role_of(&mallory.key()), None);
    assert_eq!(
        result.void(mallorys.key()),
        sorted(&[&way_in, &invite]),
        "the join is void with all that came of it"
    );
    assert_eq!(result.void(second.key()).len(), 2);
    // Who had joined by then stays.
    assert_eq!(result.state.role_of(&lovelace.key()), Some(Role::Member));
    assert_eq!(result.titles(), ["by lovelace"]);
}

#[test]
fn the_removal_of_a_member_by_who_was_removed_meanwhile_removes_nobody() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let base = owners.with_owner(&owners.base, 2_010, fixture.member.key());
    let mut by_grace = base.clone();
    let body = owners.member_removal_by_grace(owners.hopper.key());
    let removal = owners.grace(&mut by_grace, 3_000, body);
    let mut by_hopper = base.clone();
    owners.hopper_writes(&mut by_hopper, 3_001, define_agent("coder"));
    owners.hopper_writes(&mut by_hopper, 3_002, create("by hopper"));
    let mut founders = base.clone();
    owners.founder_removes(&mut founders, 3_003, fixture.member.key());

    let result = in_every_order(&base, &[&by_grace, &by_hopper, &founders]);
    assert_eq!(
        result.void(fixture.member_device.key()),
        [removal.id()],
        "grace was removed by the founder"
    );
    assert_eq!(
        owners.roles(&result),
        [Some(Role::Founder), None, Some(Role::Member)]
    );
    assert_eq!(result.titles(), ["by hopper"]);
    assert_eq!(result.state.agents().count(), 1);
    let hopper = result.state.member(&owners.hopper.key()).unwrap();
    assert_eq!(hopper.devices, [owners.hoppers.key()].into());
}

#[test]
fn their_agents_and_sessions_are_gone_from_dispatch_also_on_tasks_of_others() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let mut peer = owners.base.clone();
    let task = TaskId::from(owners.grace(&mut peer, 3_000, create("of grace")).id());
    let reviewed = TaskId::from(owners.grace(&mut peer, 3_001, create("reviewed")).id());
    owners.hopper_writes(&mut peer, 3_002, define_supervisor("coder"));
    let started = owners.hopper_writes(&mut peer, 3_003, start_session("coder", task));
    let active = moved_by(task, TaskState::Active, started.id().into());
    owners.hopper_writes(&mut peer, 3_004, active);
    let review = start_review("coder", reviewed, None);
    let review = owners.hopper_writes(&mut peer, 3_005, review);
    let role = SessionRole::Review {
        commit: None,
        step: None,
    };
    assert!(peer.state.holder(reviewed, &role).is_some());

    owners.founder_removes(&mut peer, 3_006, owners.hopper.key());
    let ended = |session: &Event| {
        let session = peer.state.session(SessionId::from(session.id())).unwrap();
        session.ended().map(|ended| ended.reason)
    };
    assert_eq!(ended(&started), Some(EndReason::DeviceRemoved));
    assert_eq!(ended(&review), Some(EndReason::DeviceRemoved));
    assert!(peer.state.holder(reviewed, &role).is_none());
    assert_eq!(state_of(&peer, task), TaskState::Open);
    assert_eq!(peer.state.agents().count(), 0);
    let agent = AgentId {
        principal: owners.hopper.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let laptop = owners.hoppers.key();
    assert!(peer.state.auto_agents(laptop).is_empty());
    assert!(!peer.state.has_free_slot(laptop, &agent));
    assert!((peer.state.dispatchable(laptop, &agent, &Default::default())).is_empty());
    assert!(!peer.state.may_merge(laptop));
    // What they wrote stays theirs.
    let by = peer.state.actor_label(&Actor::Agent {
        agent,
        session: started.id().into(),
    });
    assert!(by.starts_with("@hopper/coder/"), "{by}");
    let founder = &fixture.founder;
    let own = peer.write(&fixture.devices[0], founder, 3_007, define_agent("coder"));
    assert!(peer.state.counts(&own));
}

#[test]
fn blockers_that_waited_on_them_are_in_the_inbox_of_each_owner() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let (founder, grace, hopper) = (&fixture.founder, &fixture.member, &owners.hopper);
    let mut peer = owners.base.clone();
    let task = TaskId::from(owners.hopper_writes(&mut peer, 3_000, create("work")).id());
    owners.hopper_writes(&mut peer, 3_001, define_agent("coder"));
    let mut blocks = |now_ms, text: &str| {
        CommentId::from(owners.grace(&mut peer, now_ms, blocker(task, text)).id())
    };
    let named = blocks(3_002, "@hopper which one?");
    let on_agent = blocks(3_003, "@hopper/coder and you?");
    let on_ada = blocks(3_004, "@ada, or @hopper?");
    let own = owners.hopper_writes(&mut peer, 3_005, blocker(task, "I do not know"));
    let own = CommentId::from(own.id());
    assert_eq!(blockers_of(&peer, hopper), [named, own]);
    assert_eq!(blockers_of(&peer, founder), [on_ada]);

    owners.founder_removes(&mut peer, 3_006, hopper.key());
    let in_order = |mut comments: Vec<CommentId>| {
        comments.sort();
        comments
    };
    assert_eq!(
        in_order(blockers_of(&peer, founder)),
        in_order(vec![named, on_agent, on_ada, own])
    );
    assert!(blockers_of(&peer, grace).is_empty(), "grace is no owner");
    owners.add(&mut peer, 3_007, grace.key());
    assert_eq!(
        in_order(blockers_of(&peer, grace)),
        in_order(vec![named, on_agent, own])
    );
    // One answers, and it waits on none of them any more.
    owners.grace(&mut peer, 3_008, resolving(task, "the first", &[named]));
    assert!(!blockers_of(&peer, founder).contains(&named));

    // A supervisor takes those that name nobody, as before, and not those that named them.
    owners.grace(&mut peer, 3_009, define_supervisor("boss"));
    let waits_on = |comment: CommentId| {
        let Some(TaskEntry::Live(live)) = peer.state.task(task) else {
            panic!("the task is live");
        };
        peer.state.waits_on(&live.item().comments()[&comment])
    };
    assert_eq!(waits_on(on_agent), WaitsOn::Owners);
    assert_eq!(waits_on(own), WaitsOn::Supervisor);
    let boss = AgentId {
        principal: grace.key(),
        name: AgentName::new("boss").unwrap(),
    };
    let supervises = peer.state.agent(&boss.name, boss.principal).unwrap();
    assert!(supervises.roles.contains(AgentRole::Supervise));
}

#[test]
fn a_mention_of_them_asks_no_one_and_their_handle_stays_on_what_they_wrote() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let (grace, hopper) = (&fixture.member, &owners.hopper);
    let mut peer = owners.base.clone();
    let task = TaskId::from(owners.hopper_writes(&mut peer, 3_000, create("work")).id());
    owners.hopper_writes(&mut peer, 3_001, define_agent("coder"));
    owners.grace(&mut peer, 3_002, comment(task, "@hopper look"));
    // An agent of the same name, which the short mention does not mean.
    owners.grace(&mut peer, 3_003, define_agent("hopper"));
    let short = Mention::Short("hopper".into());
    let of_agent = Mention::Agent {
        principal: "hopper".into(),
        agent: "coder".into(),
    };
    assert_eq!(
        peer.state.mention(&short),
        Some(MentionTarget::Principal(hopper.key()))
    );
    assert_eq!(mentions_of(&peer, hopper), 1);

    owners.founder_removes(&mut peer, 3_004, hopper.key());
    assert_eq!(peer.state.mention(&short), None);
    assert_eq!(peer.state.mention(&of_agent), None);
    assert_eq!(mentions_of(&peer, hopper), 0);
    assert_eq!(peer.state.principal_label(&hopper.key()), "@hopper");
    assert_eq!(peer.titles(), ["work"]);

    // The handle stays taken: a new member would be asked what the old one was.
    let (invite, _) = member_invited_by(&peer.state, &fixture.founder, "hopper", [9; 32]);
    assert_eq!(
        peer.state.check_member_invite(&invite, 3_005),
        Err(PolicyViolation::HandleOfFormerMember(
            Handle::new("hopper").unwrap()
        ))
    );
    let (invite, _) = member_invited_by(&peer.state, grace, "hopper2", [9; 32]);
    assert_eq!(peer.state.check_member_invite(&invite, 3_005), Ok(()));
}

#[test]
fn of_two_members_with_one_handle_the_one_who_stays_has_it() {
    let owners = Owners::members();
    let fixture = &owners.fixture;
    let base = &owners.base;
    let (invite, secret) = fixture.member_invite(&base.state, "lovelace", 3_000, 99_000);
    let mut peer = base.clone();
    peer.applies(&invite);
    // The code leaked, and both joined where the other was not heard of.
    let [lovelace, impostor] =
        [90, 91].map(|seed| PrincipalSigner::from_bytes(&[seed; 32]).unwrap());
    let joins = [(&lovelace, 92), (&impostor, 93)].map(|(principal, seed)| {
        fixture.join_member(
            &peer.state,
            &device(seed),
            principal,
            &invite,
            &secret,
            3_001,
        )
    });
    joins.iter().for_each(|join| peer.applies(join));
    let short = Mention::Short("lovelace".into());
    assert_eq!(peer.state.mention(&short), None);

    owners.founder_removes(&mut peer, 3_002, impostor.key());
    assert!(!peer.state.shares_handle(&lovelace.key()));
    assert_eq!(
        peer.state.mention(&short),
        Some(MentionTarget::Principal(lovelace.key()))
    );
    assert_eq!(peer.state.principal_label(&lovelace.key()), "@lovelace");
    assert_eq!(
        peer.state.principal_label(&impostor.key()),
        impostor.key().fmt_short()
    );
}
