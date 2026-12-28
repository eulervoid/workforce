//! Deterministic fixtures for tests in this and downstream crates (feature `testing`).

use std::collections::BTreeMap;

use crate::autonomy::Autonomy;
use crate::body::StepId;
use crate::crdt::SetChange;
use crate::event::{
    AgentDefined, BundleChange, BundleCreated, BundleEdited, BundleMoved, Change, CommentKind,
    Commented, DeviceBound, DeviceProfile, DeviceRemoved, DraftRead, Event, EventBody,
    EventBuilder, ForkAnnounced, ForkPoint, Genesis, HoldLifted, HoldPlaced, InviteCreated,
    InviteKind, ItemRef, MemberAccepted, MemberJoined, MemberRemoved, MentionsRead, OwnerAdded,
    OwnerRemoved, PolicySet, SessionEnded, SessionStarted, SessionUsage, TaskCreated, TaskEdited,
    TaskLinked, TaskMoved, WorkforceRenamed,
};
use crate::hlc::Hlc;
use crate::hold::HoldScope;
use crate::id::{BundleId, CommentId, EventId, ItemId, SessionId, TaskId, WorkforceId};
use crate::identity::{
    Actor, AgentId, DeviceKey, DeviceSigner, InviteSigner, MemberSeed, PrincipalKey,
    PrincipalSigner, Signed,
};
use crate::item::Priority;
pub use crate::item::{BundleState, TaskState};
use crate::name::{AgentName, Handle, HarnessName, ReviewLevelName};
use crate::policy::{BranchName, DEFAULT_POLICY_TOML};
use crate::session::{AgentRole, AgentRoles, CommitId, EndReason, SessionRole, Verdict};
use crate::state::{State, Trust};
use crate::usage::{Tokens, Usage};

/// A workforce founded by `@ada` (an owner with several devices) plus a plain member `@grace`.
pub struct Fixture {
    pub founder: PrincipalSigner,
    pub member: PrincipalSigner,
    pub devices: Vec<DeviceSigner>,
    pub member_device: DeviceSigner,
    pub genesis: Event,
}

fn seeded_signer<T>(seed: u8, make: impl Fn(&[u8]) -> T) -> T {
    make(&[seed; 32])
}

impl Fixture {
    pub fn new(founder_devices: usize) -> Self {
        let founder = seeded_signer(1, |bytes| PrincipalSigner::from_bytes(bytes).unwrap());
        let member = seeded_signer(2, |bytes| PrincipalSigner::from_bytes(bytes).unwrap());
        let devices: Vec<DeviceSigner> = (0..founder_devices)
            .map(|index| {
                seeded_signer(10 + index as u8, |bytes| {
                    DeviceSigner::from_bytes(bytes).unwrap()
                })
            })
            .collect();
        let member_device = seeded_signer(100, |bytes| DeviceSigner::from_bytes(bytes).unwrap());
        let genesis = Genesis {
            name: "demo".into(),
            founder: MemberSeed {
                principal: founder.key(),
                handle: Handle::new("ada").unwrap(),
                devices: devices.iter().map(DeviceSigner::key).collect(),
                previous: vec![],
            },
            members: vec![MemberSeed {
                principal: member.key(),
                handle: Handle::new("grace").unwrap(),
                devices: vec![member_device.key()],
                previous: vec![],
            }],
            policy: DEFAULT_POLICY_TOML.replace("review = \"manual\"\n", "review = \"none\"\n"),
            forked_from: None,
        };
        let body = EventBody::Genesis(Signed::sign(&founder, None, genesis).unwrap());
        let genesis =
            EventBuilder::genesis(devices[0].key(), Actor::Principal(founder.key()), 1_000)
                .sign(&devices[0], body)
                .unwrap();
        Self {
            founder,
            member,
            devices,
            member_device,
            genesis,
        }
    }

    pub fn workforce(&self) -> WorkforceId {
        self.genesis.id().into()
    }

    /// A fresh replica that has applied genesis.
    pub fn state(&self) -> State {
        let mut state = State::new();
        state
            .receive(self.genesis.clone(), Trust::Untrusted)
            .expect("genesis is valid");
        state
    }

    pub fn founder_actor(&self) -> Actor {
        Actor::Principal(self.founder.key())
    }

    /// The founder's agent `name` acting in `session`.
    pub fn agent_actor(&self, name: &str, session: SessionId) -> Actor {
        Actor::Agent {
            agent: AgentId {
                principal: self.founder.key(),
                name: AgentName::new(name).unwrap(),
            },
            session,
        }
    }

    /// Authors the founder's next event on `device` as seen by `state`. Does not apply it.
    pub fn author(&self, state: &State, device: usize, now_ms: u64, body: EventBody) -> Event {
        self.author_as(state, device, self.founder_actor(), now_ms, body)
    }

    /// Like [`Fixture::author`], with another actor for the same principal.
    pub fn author_as(
        &self,
        state: &State,
        device: usize,
        actor: Actor,
        now_ms: u64,
        body: EventBody,
    ) -> Event {
        let signer = &self.devices[device];
        state
            .builder(signer.key(), actor, now_ms)
            .expect("state has a genesis")
            .sign(signer, body)
            .unwrap()
    }

    /// Authors and applies in one step; returns the event.
    pub fn apply(&self, state: &mut State, device: usize, now_ms: u64, body: EventBody) -> Event {
        let event = self.author(state, device, now_ms, body);
        state
            .receive(event.clone(), Trust::Untrusted)
            .unwrap_or_else(|error| panic!("event should be valid: {error}"));
        event
    }

    /// Authors the member's next event on their device, as seen by `state`, and applies it.
    pub fn apply_as_member(&self, state: &mut State, now_ms: u64, body: EventBody) -> Event {
        let event = state
            .builder(
                self.member_device.key(),
                Actor::Principal(self.member.key()),
                now_ms,
            )
            .expect("state has a genesis")
            .sign(&self.member_device, body)
            .unwrap();
        state
            .receive(event.clone(), Trust::Untrusted)
            .unwrap_or_else(|error| panic!("event should be valid: {error}"));
        event
    }

    /// A fork of `parent` made on device 0, leaving device 1 out. The founder is `founder`, a new
    /// principal key when it differs from the one of this fixture.
    pub fn fork(&self, parent: &State, founder: &PrincipalSigner, now_ms: u64) -> Event {
        self.fork_at(
            parent,
            parent.heads().iter().copied().collect(),
            founder,
            now_ms,
        )
    }

    /// Like [`Fixture::fork`], at `heads` instead of the heads of `parent`.
    pub fn fork_at(
        &self,
        parent: &State,
        heads: Vec<EventId>,
        founder: &PrincipalSigner,
        now_ms: u64,
    ) -> Event {
        let old = self.founder.key();
        let genesis = Genesis {
            name: "demo (fork)".into(),
            founder: MemberSeed {
                principal: founder.key(),
                handle: Handle::new("ada").unwrap(),
                devices: vec![self.devices[0].key()],
                previous: if founder.key() == old {
                    vec![]
                } else {
                    vec![old]
                },
            },
            members: vec![MemberSeed {
                principal: self.member.key(),
                handle: Handle::new("grace").unwrap(),
                devices: vec![self.member_device.key()],
                previous: vec![],
            }],
            policy: DEFAULT_POLICY_TOML.into(),
            forked_from: Some(ForkPoint {
                workforce: self.workforce(),
                heads,
            }),
        };
        let body = EventBody::Genesis(Signed::sign(founder, None, genesis).unwrap());
        parent
            .fork_genesis_builder(
                self.devices[0].key(),
                Actor::Principal(founder.key()),
                now_ms,
            )
            .unwrap()
            .sign(&self.devices[0], body)
            .unwrap()
    }

    /// An invite for the founder's principal, authored on device 0.
    pub fn invite(&self, state: &State, now_ms: u64, expires_ms: u64) -> (Event, InviteSigner) {
        self.invite_of_kind(state, InviteKind::Device, now_ms, expires_ms)
    }

    /// An invite by the founder for a new member with `handle`, authored on device 0.
    pub fn member_invite(
        &self,
        state: &State,
        handle: &str,
        now_ms: u64,
        expires_ms: u64,
    ) -> (Event, InviteSigner) {
        let kind = InviteKind::Member {
            handle: Handle::new(handle).unwrap(),
        };
        self.invite_of_kind(state, kind, now_ms, expires_ms)
    }

    fn invite_of_kind(
        &self,
        state: &State,
        kind: InviteKind,
        now_ms: u64,
        expires_ms: u64,
    ) -> (Event, InviteSigner) {
        // Seeded by the time, so two invites made at different times differ.
        let mut random = [3; 32];
        random[..8].copy_from_slice(&now_ms.to_le_bytes());
        let secret = InviteSigner::generate(random);
        let body = EventBody::InviteCreated(
            Signed::sign(
                &self.founder,
                Some(self.workforce()),
                InviteCreated {
                    kind,
                    invite: secret.key(),
                    expires_ms,
                },
            )
            .unwrap(),
        );
        (self.author(state, 0, now_ms, body), secret)
    }

    /// The first event of `joiner`: redeems the member invite `invite` for the new member
    /// `principal`, who signs that they accept it for this device.
    pub fn join_member(
        &self,
        state: &State,
        joiner: &DeviceSigner,
        principal: &PrincipalSigner,
        invite: &Event,
        secret: &InviteSigner,
        now_ms: u64,
    ) -> Event {
        let proof = secret
            .prove(self.workforce(), invite.id(), joiner.key())
            .unwrap();
        let accepted = Signed::sign(
            principal,
            Some(self.workforce()),
            MemberAccepted {
                invite: invite.id(),
                device: joiner.key(),
            },
        )
        .unwrap();
        state
            .builder(joiner.key(), Actor::Principal(principal.key()), now_ms)
            .expect("state has a genesis")
            .depending_on(invite.id())
            .sign(
                joiner,
                EventBody::MemberJoined(MemberJoined {
                    invite: invite.id(),
                    proof,
                    accepted,
                }),
            )
            .unwrap()
    }

    /// The first event of `joiner`: redeems `invite` for the founder's principal.
    pub fn bind(
        &self,
        state: &State,
        joiner: &DeviceSigner,
        invite: &Event,
        secret: &InviteSigner,
        now_ms: u64,
    ) -> Event {
        let proof = secret
            .prove(self.workforce(), invite.id(), joiner.key())
            .unwrap();
        state
            .builder(joiner.key(), self.founder_actor(), now_ms)
            .expect("state has a genesis")
            .depending_on(invite.id())
            .sign(
                joiner,
                EventBody::DeviceBound(DeviceBound {
                    invite: invite.id(),
                    proof,
                }),
            )
            .unwrap()
    }

    /// The removal of `device`, signed by the founder for the event that device `by` writes.
    pub fn remove_device(&self, by: usize, device: DeviceKey) -> EventBody {
        removal(
            &self.founder,
            self.workforce(),
            self.devices[by].key(),
            device,
        )
    }

    /// A policy signed by `signer` for the event that `device` would write next on `state` at
    /// `now_ms`, for the workforce of `state`.
    pub fn policy_set(
        &self,
        state: &State,
        device: usize,
        now_ms: u64,
        signer: &PrincipalSigner,
        source: &str,
    ) -> EventBody {
        let hlc = state
            .builder(
                self.devices[device].key(),
                Actor::Principal(signer.key()),
                now_ms,
            )
            .expect("state has a genesis")
            .hlc();
        EventBody::PolicySet(
            Signed::sign(
                signer,
                state.workforce_id(),
                PolicySet {
                    policy: source.into(),
                    hlc,
                },
            )
            .unwrap(),
        )
    }

    /// A rename signed by `signer` for the event that `device` would write next on `state` at
    /// `now_ms`, for the workforce of `state`.
    pub fn rename(
        &self,
        state: &State,
        device: usize,
        now_ms: u64,
        signer: &PrincipalSigner,
        name: &str,
    ) -> EventBody {
        let hlc = state
            .builder(
                self.devices[device].key(),
                Actor::Principal(signer.key()),
                now_ms,
            )
            .expect("state has a genesis")
            .hlc();
        EventBody::WorkforceRenamed(
            Signed::sign(
                signer,
                state.workforce_id(),
                WorkforceRenamed {
                    name: name.into(),
                    hlc,
                },
            )
            .unwrap(),
        )
    }
}

/// The removal of `device`, signed by `signer` for an event that `written_by` writes.
pub fn removal(
    signer: &PrincipalSigner,
    workforce: WorkforceId,
    written_by: DeviceKey,
    device: DeviceKey,
) -> EventBody {
    let statement = DeviceRemoved { device, written_by };
    EventBody::DeviceRemoved(Signed::sign(signer, Some(workforce), statement).unwrap())
}

/// The removal of the member `principal`, signed by `signer` for an event that `written_by` writes.
pub fn member_removal(
    signer: &PrincipalSigner,
    workforce: WorkforceId,
    written_by: DeviceKey,
    principal: PrincipalKey,
) -> EventBody {
    let statement = MemberRemoved {
        principal,
        written_by,
    };
    EventBody::MemberRemoved(Signed::sign(signer, Some(workforce), statement).unwrap())
}

/// The addition of `principal` as an owner, signed by `signer` for the event that `device` writes
/// next on `state` at `now_ms`.
pub fn owner_added(
    state: &State,
    device: DeviceKey,
    signer: &PrincipalSigner,
    now_ms: u64,
    principal: PrincipalKey,
) -> EventBody {
    let hlc = next_hlc(state, device, signer, now_ms);
    let statement = OwnerAdded { principal, hlc };
    EventBody::OwnerAdded(Signed::sign(signer, state.workforce_id(), statement).unwrap())
}

/// The removal of `principal` from the owners, as [`owner_added`] makes the addition.
pub fn owner_removed(
    state: &State,
    device: DeviceKey,
    signer: &PrincipalSigner,
    now_ms: u64,
    principal: PrincipalKey,
) -> EventBody {
    let statement = OwnerRemoved {
        principal,
        hlc: next_hlc(state, device, signer, now_ms),
        written_by: device,
    };
    EventBody::OwnerRemoved(Signed::sign(signer, state.workforce_id(), statement).unwrap())
}

/// A rename signed by `signer`, as [`owner_added`] makes the addition of an owner.
pub fn renamed_by(
    state: &State,
    device: DeviceKey,
    signer: &PrincipalSigner,
    now_ms: u64,
    name: &str,
) -> EventBody {
    let statement = WorkforceRenamed {
        name: name.into(),
        hlc: next_hlc(state, device, signer, now_ms),
    };
    EventBody::WorkforceRenamed(Signed::sign(signer, state.workforce_id(), statement).unwrap())
}

/// An invite for a new member with `handle`, signed by `signer`, and its secret, made from `seed`.
pub fn member_invited_by(
    state: &State,
    signer: &PrincipalSigner,
    handle: &str,
    seed: [u8; 32],
) -> (EventBody, InviteSigner) {
    let kind = InviteKind::Member {
        handle: Handle::new(handle).unwrap(),
    };
    invited_by(state, signer, kind, seed)
}

/// An invite that replaces the removed key `principal`, signed by `signer`, and its secret, made
/// from `seed`.
pub fn replacement_invited_by(
    state: &State,
    signer: &PrincipalSigner,
    principal: PrincipalKey,
    seed: [u8; 32],
) -> (EventBody, InviteSigner) {
    invited_by(state, signer, InviteKind::Replacement { principal }, seed)
}

/// An invite for another device of `signer`, and its secret, made from `seed`.
pub fn device_invited_by(
    state: &State,
    signer: &PrincipalSigner,
    seed: [u8; 32],
) -> (EventBody, InviteSigner) {
    invited_by(state, signer, InviteKind::Device, seed)
}

fn invited_by(
    state: &State,
    signer: &PrincipalSigner,
    kind: InviteKind,
    seed: [u8; 32],
) -> (EventBody, InviteSigner) {
    let secret = InviteSigner::generate(seed);
    let statement = InviteCreated {
        kind,
        invite: secret.key(),
        expires_ms: 99_000,
    };
    let signed = Signed::sign(signer, state.workforce_id(), statement).unwrap();
    (EventBody::InviteCreated(signed), secret)
}

/// The first event of `joiner`, which redeems a device invite of `principal`.
pub fn bound_by(
    state: &State,
    joiner: &DeviceSigner,
    principal: &PrincipalSigner,
    invite: &Event,
    secret: &InviteSigner,
    now_ms: u64,
) -> Event {
    let workforce = state.workforce_id().expect("state has a genesis");
    let bound = DeviceBound {
        invite: invite.id(),
        proof: secret.prove(workforce, invite.id(), joiner.key()).unwrap(),
    };
    state
        .builder(joiner.key(), Actor::Principal(principal.key()), now_ms)
        .unwrap()
        .depending_on(invite.id())
        .sign(joiner, EventBody::DeviceBound(bound))
        .unwrap()
}

/// A policy signed by `signer`, as [`owner_added`] makes the addition of an owner.
pub fn policy_set_by(
    state: &State,
    device: DeviceKey,
    signer: &PrincipalSigner,
    now_ms: u64,
    source: &str,
) -> EventBody {
    let statement = PolicySet {
        policy: source.into(),
        hlc: next_hlc(state, device, signer, now_ms),
    };
    EventBody::PolicySet(Signed::sign(signer, state.workforce_id(), statement).unwrap())
}

fn next_hlc(state: &State, device: DeviceKey, signer: &PrincipalSigner, now_ms: u64) -> Hlc {
    state
        .builder(device, Actor::Principal(signer.key()), now_ms)
        .expect("state has a genesis")
        .hlc()
}

pub fn create(title: &str) -> EventBody {
    EventBody::TaskCreated(TaskCreated {
        title: title.into(),
        body: String::new(),
        priority: Some(Priority::DEFAULT),
        labels: vec![],
        requires: vec![],
        review: None,
        recovery: None,
        bundle: None,
        depends_on: vec![],
        target: None,
        state: TaskState::Open,
    })
}

pub fn create_in(title: &str, state: TaskState) -> EventBody {
    let EventBody::TaskCreated(mut created) = create(title) else {
        unreachable!()
    };
    created.state = state;
    EventBody::TaskCreated(created)
}

pub fn create_with_body(title: &str, body: &str) -> EventBody {
    let EventBody::TaskCreated(mut created) = create(title) else {
        unreachable!()
    };
    created.body = body.into();
    EventBody::TaskCreated(created)
}

pub fn moved(item: TaskId, to: TaskState) -> EventBody {
    EventBody::TaskMoved(TaskMoved {
        task: item,
        to,
        by_session: None,
        because: None,
    })
}

/// `task` moves to `to` for `session`, as its daemon writes when it starts or ends.
pub fn moved_by(task: TaskId, to: TaskState, session: SessionId) -> EventBody {
    EventBody::TaskMoved(TaskMoved {
        task,
        to,
        by_session: Some(session),
        because: None,
    })
}

pub fn depends_on(item: TaskId, target: TaskId) -> EventBody {
    EventBody::TaskLinked(TaskLinked {
        task: item,
        depends_on: SetChange::Add(target),
    })
}

pub fn edit(item: TaskId, change: Change) -> EventBody {
    EventBody::TaskEdited(TaskEdited {
        task: item,
        changes: vec![change],
    })
}

pub fn create_bundle(title: &str, state: BundleState) -> EventBody {
    EventBody::BundleCreated(BundleCreated {
        title: title.into(),
        body: String::new(),
        priority: Some(Priority::DEFAULT),
        target: None,
        state,
    })
}

pub fn bundle_moved(bundle: BundleId, to: BundleState) -> EventBody {
    EventBody::BundleMoved(BundleMoved {
        bundle,
        to,
        because: None,
    })
}

pub fn edit_bundle(bundle: BundleId, change: BundleChange) -> EventBody {
    EventBody::BundleEdited(BundleEdited {
        bundle,
        changes: vec![change],
    })
}

/// Puts `task` in `bundle`, or takes it out of its bundle for `None`.
pub fn put_in_bundle(task: TaskId, bundle: Option<BundleId>) -> EventBody {
    edit(task, Change::Bundle(bundle))
}

pub fn archive(item: impl Into<ItemId>) -> EventBody {
    EventBody::ItemArchived(ItemRef { item: item.into() })
}

pub fn unarchive(item: impl Into<ItemId>) -> EventBody {
    EventBody::ItemUnarchived(ItemRef { item: item.into() })
}

pub fn comment(item: impl Into<ItemId>, text: &str) -> EventBody {
    EventBody::Commented(Commented::plain(item.into(), text))
}

/// The principal has read the mentions on `item` up to the comment `up_to`.
pub fn mentions_read(item: impl Into<ItemId>, up_to: CommentId) -> EventBody {
    EventBody::MentionsRead(MentionsRead {
        item: item.into(),
        up_to,
    })
}

/// The principal has read the draft `item`.
pub fn draft_read(item: impl Into<ItemId>) -> EventBody {
    EventBody::DraftRead(DraftRead { item: item.into() })
}

/// Places a hold on `scope`, without a note.
pub fn place_hold(scope: HoldScope) -> EventBody {
    EventBody::HoldPlaced(HoldPlaced { scope, note: None })
}

/// Lifts the hold that the event `hold` placed.
pub fn lift_hold(hold: &Event) -> EventBody {
    EventBody::HoldLifted(HoldLifted { hold: hold.id() })
}

pub fn blocker(item: TaskId, text: &str) -> EventBody {
    EventBody::Commented(Commented {
        kind: CommentKind::Blocker,
        ..Commented::plain(item.into(), text)
    })
}

pub fn change_request(item: TaskId, text: &str) -> EventBody {
    EventBody::Commented(Commented {
        kind: CommentKind::ChangeRequest,
        ..Commented::plain(item.into(), text)
    })
}

pub fn resolving(item: TaskId, text: &str, resolves: &[CommentId]) -> EventBody {
    EventBody::Commented(Commented {
        resolves: resolves.to_vec(),
        ..Commented::plain(item.into(), text)
    })
}

pub fn define_agent(name: &str) -> EventBody {
    EventBody::AgentDefined(AgentDefined {
        name: AgentName::new(name).unwrap(),
        harness: HarnessName::new("opencode").unwrap(),
        model: None,
        instructions: None,
        capabilities: vec![],
        roles: AgentRoles::default(),
        autonomy: Autonomy::default(),
    })
}

pub fn start_session(agent: &str, item: TaskId) -> EventBody {
    start_session_as(agent, item, SessionRole::Work)
}

pub fn start_session_as(agent: &str, item: TaskId, role: SessionRole) -> EventBody {
    EventBody::SessionStarted(SessionStarted {
        agent: AgentName::new(agent).unwrap(),
        task: item,
        role,
    })
}

pub fn end_session(session: SessionId, reason: EndReason) -> EventBody {
    EventBody::SessionEnded(SessionEnded {
        session,
        reason,
        because: None,
        head: None,
    })
}

/// What a session used: `turns` turns of `output` output tokens of one model.
pub fn usage(turns: u32, output: u64) -> Usage {
    let mut usage = Usage {
        counting: 1,
        turns,
        ..Usage::default()
    };
    usage.add_tokens(
        Some("model"),
        Tokens {
            output,
            ..Tokens::default()
        },
    );
    usage
}

pub fn count_usage(session: SessionId, usage: Usage) -> EventBody {
    EventBody::SessionUsage(SessionUsage { session, usage })
}

/// A work session ends with `reason`, naming where its branch is.
/// Where the time of `session`'s turns went, as its daemon counted it.
pub fn count_time(session: SessionId, tool_time: crate::usage::ToolTime) -> EventBody {
    EventBody::SessionTime(crate::event::SessionTime { session, tool_time })
}

pub fn end_session_at(session: SessionId, reason: EndReason, head: CommitId) -> EventBody {
    EventBody::SessionEnded(SessionEnded {
        session,
        reason,
        because: None,
        head: Some(head),
    })
}

/// A work session submits `commit`.
pub fn submit_session(session: SessionId, commit: CommitId) -> EventBody {
    end_session_at(session, EndReason::Submitted, commit)
}

/// A comment about a step of the item's body: a report, when a session writes it.
pub fn on_step(item: TaskId, text: &str, step: StepId) -> EventBody {
    EventBody::Commented(Commented {
        step: Some(step),
        ..Commented::plain(item.into(), text)
    })
}

/// A task that is in `bundle` and waits for `depends_on` from its first event.
pub fn create_placed(title: &str, bundle: Option<BundleId>, depends_on: &[TaskId]) -> EventBody {
    let EventBody::TaskCreated(mut created) = create(title) else {
        unreachable!("`create` makes a `TaskCreated`")
    };
    created.bundle = bundle;
    created.depends_on = depends_on.to_vec();
    EventBody::TaskCreated(created)
}

/// An item that needs the review level `review`.
pub fn create_reviewed(title: &str, review: &str) -> EventBody {
    let EventBody::TaskCreated(mut created) = create(title) else {
        unreachable!("`create` makes an `TaskCreated`")
    };
    created.review = Some(ReviewLevelName::new(review).unwrap());
    EventBody::TaskCreated(created)
}

/// An agent that only supervises.
pub fn define_supervisor(name: &str) -> EventBody {
    let EventBody::AgentDefined(mut defined) = define_agent(name) else {
        unreachable!("`define_agent` makes an `AgentDefined`")
    };
    defined.roles = [AgentRole::Supervise].into();
    EventBody::AgentDefined(defined)
}

pub fn review_of(item: TaskId, review: Option<&str>) -> EventBody {
    edit(
        item,
        Change::ReviewLevel(review.map(|name| ReviewLevelName::new(name).unwrap())),
    )
}

/// An agent with capabilities.
pub fn define_agent_with(name: &str, capabilities: &[&str]) -> EventBody {
    let EventBody::AgentDefined(mut defined) = define_agent(name) else {
        unreachable!("`define_agent` makes an `AgentDefined`")
    };
    defined.capabilities = capabilities
        .iter()
        .map(|capability| crate::name::Requirement::new(*capability).unwrap())
        .collect();
    EventBody::AgentDefined(defined)
}

/// A session of `agent` that reviews `commit` of `item`, for the step without a name.
pub fn start_review(agent: &str, item: TaskId, commit: impl Into<Option<CommitId>>) -> EventBody {
    start_review_step(agent, item, commit, None)
}

/// A session of `agent` that reviews `commit` of `item`, for the step called `step`.
pub fn start_review_step(
    agent: &str,
    item: TaskId,
    commit: impl Into<Option<CommitId>>,
    step: Option<&str>,
) -> EventBody {
    EventBody::SessionStarted(SessionStarted {
        agent: AgentName::new(agent).unwrap(),
        task: item,
        role: SessionRole::Review {
            commit: commit.into(),
            step: step.map(|name| crate::name::ReviewStepName::new(name).unwrap()),
        },
    })
}

pub fn verdict(item: TaskId, commit: impl Into<Option<CommitId>>, verdict: Verdict) -> EventBody {
    EventBody::Reviewed(crate::event::Reviewed {
        task: item,
        commit: commit.into(),
        verdict,
        because: None,
        round_limit_reached: None,
    })
}

pub fn merged(item: TaskId, reviewed: CommitId, commit: CommitId) -> EventBody {
    EventBody::Merged(crate::event::Merged {
        task: item,
        reviewed,
        commit,
        target: main_branch(),
        onto: None,
    })
}

/// A merge that moved the target from `onto` to `commit`.
pub fn merged_onto(
    item: TaskId,
    reviewed: CommitId,
    commit: CommitId,
    onto: CommitId,
) -> EventBody {
    EventBody::Merged(crate::event::Merged {
        task: item,
        reviewed,
        commit,
        target: main_branch(),
        onto: Some(onto),
    })
}

/// `main` moved from `onto` to `commit`, by a push.
pub fn target_moved(commit: CommitId, onto: CommitId) -> EventBody {
    EventBody::TargetMoved(crate::event::TargetMoved {
        target: main_branch(),
        commit,
        onto,
    })
}

pub fn branch(name: &str) -> BranchName {
    BranchName::new(name).unwrap()
}

/// `main`, the target of the default policy.
pub fn main_branch() -> BranchName {
    branch("main")
}

/// `body`, a `TaskCreated`, `BundleCreated`, `Merged` or `TargetMoved`, with the target `name`.
pub fn into_target(mut body: EventBody, name: &str) -> EventBody {
    if let EventBody::TaskCreated(created) = &mut body {
        created.target = Some(branch(name));
    } else if let EventBody::BundleCreated(created) = &mut body {
        created.target = Some(branch(name));
    } else if let EventBody::Merged(merged) = &mut body {
        merged.target = branch(name);
    } else if let EventBody::TargetMoved(moved) = &mut body {
        moved.target = branch(name);
    } else {
        panic!("a `{}` names no target", body.name());
    }
    body
}

pub fn merge_claimed(item: TaskId, commit: CommitId) -> EventBody {
    EventBody::MergeClaimed(crate::event::MergeClaimed { task: item, commit })
}

pub fn check_failure(item: TaskId, text: &str) -> EventBody {
    EventBody::Commented(Commented {
        kind: CommentKind::CheckFailure,
        ..Commented::plain(item.into(), text)
    })
}

fn golden_commit(byte: u8) -> CommitId {
    CommitId::Git(format!("{byte:02x}").repeat(20).parse().unwrap())
}

/// A state that holds one of each kind of thing the encoding of [`State`] has a field for, from
/// fixed keys and clocks: a fork of a parent workforce that was taken in completely (so it has
/// aliases and history), with an invite, a device bound by it, device profiles, a fork
/// announcement, both policy registers, agents, sessions of each role, a reviewed and merged
/// item, and items with links, edits, supersession, steps and every kind of comment. The golden
/// tests that pin `SNAPSHOT_FORMAT` and `PROTOCOL_VERSION` encode it together with
/// [`golden_forking_state`]; extend them when `State` grows something they do not reach.
pub fn golden_state() -> State {
    let fixture = Fixture::new(2);
    let mut parent = fixture.state();
    let mut history = vec![fixture.genesis.clone()];
    let mut apply = |state: &mut State, device, now_ms, body| {
        let event = fixture.apply(state, device, now_ms, body);
        history.push(event.clone());
        event
    };
    let step_text = "Pick the units";
    let task: TaskId = apply(
        &mut parent,
        0,
        2_000,
        create_with_body("Parse durations", &format!("- [ ] {step_text}\n")),
    )
    .id()
    .into();
    let other: TaskId = apply(&mut parent, 0, 2_001, create("Print durations"))
        .id()
        .into();
    let archived: TaskId = apply(&mut parent, 1, 2_002, create("Forgotten"))
        .id()
        .into();
    apply(&mut parent, 1, 2_003, create("Old way"));
    apply(&mut parent, 0, 2_004, depends_on(task, other));
    apply(&mut parent, 0, 2_006, comment(task, "Start with seconds"));
    apply(&mut parent, 0, 2_007, blocker(task, "Which units?"));
    apply(&mut parent, 0, 2_008, change_request(other, "Add tests"));
    apply(&mut parent, 0, 2_009, check_failure(other, "fmt failed"));
    apply(
        &mut parent,
        0,
        2_010,
        edit(task, Change::Title("Parse durations (units)".into())),
    );
    apply(&mut parent, 0, 2_011, moved(other, TaskState::Open));
    apply(&mut parent, 0, 2_012, archive(archived));
    apply(
        &mut parent,
        0,
        2_013,
        EventBody::DeviceProfile(DeviceProfile {
            name: "laptop".into(),
            hardware: "gpu, os:linux".into(),
            agents: BTreeMap::from([(AgentName::new("coder").unwrap(), 2)]),
            max_sessions: 3,
        }),
    );
    let bundle: BundleId = apply(
        &mut parent,
        0,
        2_014,
        create_bundle("Durations", BundleState::Draft),
    )
    .id()
    .into();
    apply(&mut parent, 0, 2_015, put_in_bundle(task, Some(bundle)));
    apply(
        &mut parent,
        0,
        2_016,
        bundle_moved(bundle, BundleState::Open),
    );
    let before_removal = parent.clone();
    let removed_in_parent = fixture.remove_device(0, fixture.devices[1].key());
    apply(&mut parent, 0, 2_017, removed_in_parent);
    let void = fixture.author(&before_removal, 1, 2_017, create("Void in the parent"));
    parent.receive(void.clone(), Trust::Untrusted).unwrap();
    history.push(void);

    // A new principal founds the fork, so the old one becomes an alias.
    let fork_founder = PrincipalSigner::from_bytes(&[200; 32]).unwrap();
    let genesis = fixture.fork(&parent, &fork_founder, 5_000);
    let mut state = State::new();
    state.receive(genesis, Trust::Untrusted).unwrap();
    loop {
        let wanted = state.missing_parents();
        if wanted.is_empty() {
            break;
        }
        let mut batch: Vec<&Event> = history
            .iter()
            .filter(|event| wanted.contains(&event.id()))
            .collect();
        batch.sort_by_key(|event| std::cmp::Reverse((event.content.hlc, event.id())));
        for event in batch {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
    }

    let fork_actor = Actor::Principal(fork_founder.key());
    let act = |state: &mut State, device, now_ms, body| {
        let event = fixture.author_as(state, device, fork_actor.clone(), now_ms, body);
        state.receive(event.clone(), Trust::Untrusted).unwrap();
        event
    };
    act(&mut state, 0, 6_000, define_agent("coder"));
    act(
        &mut state,
        0,
        6_001,
        define_agent_with("reviewer", &["review", "strong-model"]),
    );
    let session: SessionId = act(&mut state, 0, 6_002, start_session("coder", task))
        .id()
        .into();
    act(
        &mut state,
        0,
        6_003,
        on_step(task, "chose seconds", StepId::of(step_text)),
    );
    act(
        &mut state,
        0,
        6_004,
        edit(
            task,
            Change::StepDone {
                step: StepId::of(step_text),
                done: true,
            },
        ),
    );
    act(&mut state, 0, 6_005, start_session("coder", other));
    act(
        &mut state,
        0,
        6_006,
        end_session(session, EndReason::Released),
    );
    act(&mut state, 0, 6_007, count_usage(session, usage(2, 1_000)));

    let reviewed: TaskId = act(
        &mut state,
        0,
        7_000,
        create_reviewed("Reviewed work", "critical"),
    )
    .id()
    .into();
    let coding: SessionId = act(&mut state, 0, 7_001, start_session("coder", reviewed))
        .id()
        .into();
    act(&mut state, 0, 7_002, moved(reviewed, TaskState::Review));
    act(
        &mut state,
        0,
        7_003,
        submit_session(coding, golden_commit(1)),
    );
    let reviewing: SessionId = act(
        &mut state,
        0,
        7_004,
        start_review("reviewer", reviewed, golden_commit(1)),
    )
    .id()
    .into();
    let by_reviewer = fixture.author_as(
        &state,
        0,
        Actor::Agent {
            agent: AgentId {
                principal: fork_founder.key(),
                name: AgentName::new("reviewer").unwrap(),
            },
            session: reviewing,
        },
        7_005,
        verdict(reviewed, golden_commit(1), Verdict::Approve),
    );
    state.receive(by_reviewer, Trust::Untrusted).unwrap();
    act(
        &mut state,
        0,
        7_006,
        end_session(reviewing, EndReason::Reviewed),
    );
    // A push, the merge on top of it, and a push from the same tip that lost to the merge.
    act(
        &mut state,
        0,
        7_007,
        target_moved(golden_commit(8), golden_commit(7)),
    );
    act(
        &mut state,
        0,
        7_008,
        merge_claimed(reviewed, golden_commit(1)),
    );
    act(
        &mut state,
        0,
        7_009,
        merged_onto(
            reviewed,
            golden_commit(1),
            golden_commit(9),
            golden_commit(8),
        ),
    );
    act(
        &mut state,
        0,
        7_010,
        target_moved(golden_commit(10), golden_commit(8)),
    );
    act(
        &mut state,
        0,
        7_010,
        into_target(
            target_moved(golden_commit(12), golden_commit(11)),
            "release",
        ),
    );
    act(
        &mut state,
        0,
        7_010,
        into_target(create("Released work"), "release"),
    );
    act(
        &mut state,
        0,
        7_010,
        into_target(create_bundle("Release", BundleState::Open), "release"),
    );
    let lifted = act(&mut state, 0, 7_011, place_hold(HoldScope::Workforce));
    act(&mut state, 0, 7_012, lift_hold(&lifted));
    act(
        &mut state,
        0,
        7_013,
        EventBody::HoldPlaced(HoldPlaced {
            scope: HoldScope::Device(fixture.devices[0].key()),
            note: Some("on the train".into()),
        }),
    );

    let child_workforce: WorkforceId = state.workforce_id().unwrap();
    let secret = InviteSigner::generate([3; 32]);
    let invite = act(
        &mut state,
        0,
        8_000,
        EventBody::InviteCreated(
            Signed::sign(
                &fork_founder,
                Some(child_workforce),
                InviteCreated {
                    kind: InviteKind::Device,
                    invite: secret.key(),
                    expires_ms: 9_000_000,
                },
            )
            .unwrap(),
        ),
    );
    let joiner = DeviceSigner::from_bytes(&[50; 32]).unwrap();
    let proof = secret
        .prove(child_workforce, invite.id(), joiner.key())
        .unwrap();
    let bound = state
        .builder(joiner.key(), fork_actor.clone(), 8_001)
        .unwrap()
        .depending_on(invite.id())
        .sign(
            &joiner,
            EventBody::DeviceBound(DeviceBound {
                invite: invite.id(),
                proof,
            }),
        )
        .unwrap();
    state.receive(bound, Trust::Untrusted).unwrap();
    let member_secret = InviteSigner::generate([4; 32]);
    let member_invite = act(
        &mut state,
        0,
        8_001,
        EventBody::InviteCreated(
            Signed::sign(
                &fork_founder,
                Some(child_workforce),
                InviteCreated {
                    kind: InviteKind::Member {
                        handle: Handle::new("hopper").unwrap(),
                    },
                    invite: member_secret.key(),
                    expires_ms: 9_000_000,
                },
            )
            .unwrap(),
        ),
    );
    let new_member = PrincipalSigner::from_bytes(&[51; 32]).unwrap();
    let member_device = DeviceSigner::from_bytes(&[52; 32]).unwrap();
    let joined = state
        .builder(
            member_device.key(),
            Actor::Principal(new_member.key()),
            8_001,
        )
        .unwrap()
        .depending_on(member_invite.id())
        .sign(
            &member_device,
            EventBody::MemberJoined(MemberJoined {
                invite: member_invite.id(),
                proof: member_secret
                    .prove(child_workforce, member_invite.id(), member_device.key())
                    .unwrap(),
                accepted: Signed::sign(
                    &new_member,
                    Some(child_workforce),
                    MemberAccepted {
                        invite: member_invite.id(),
                        device: member_device.key(),
                    },
                )
                .unwrap(),
            }),
        )
        .unwrap();
    state.receive(joined, Trust::Untrusted).unwrap();
    let announcement = EventBody::ForkAnnounced(
        Signed::sign(
            &fork_founder,
            Some(child_workforce),
            ForkAnnounced {
                to: WorkforceId::from(EventId::of(b"a later fork")),
                members: vec![fork_founder.key(), fixture.member.key()],
            },
        )
        .unwrap(),
    );
    act(&mut state, 0, 8_002, announcement);
    let bound_policy = fixture.policy_set(&state, 0, 8_004, &fork_founder, DEFAULT_POLICY_TOML);
    act(&mut state, 0, 8_004, bound_policy);
    // Another version admitted a comment on an item that is not there.
    let refused = comment(ItemId::from_bytes([99; 32]), "Lost");
    let refused = fixture.author_as(&state, 0, fork_actor.clone(), 8_005, refused);
    state.replay(&refused).unwrap();

    // The joined device is removed while it works on a task, and creates one of everything before
    // it hears of it.
    let working = state
        .builder(joiner.key(), fork_actor.clone(), 8_005)
        .unwrap()
        .sign(&joiner, start_session("coder", task))
        .unwrap();
    state.receive(working, Trust::Untrusted).unwrap();
    let mut unaware = state.clone();
    let removed = removal(
        &fork_founder,
        child_workforce,
        fixture.devices[0].key(),
        joiner.key(),
    );
    act(&mut state, 0, 8_006, removed);
    let void_secret = InviteSigner::generate([5; 32]);
    let invited = InviteCreated {
        kind: InviteKind::Member {
            handle: Handle::new("lovelace").unwrap(),
        },
        invite: void_secret.key(),
        expires_ms: 9_000_000,
    };
    let invited = Signed::sign(&fork_founder, Some(child_workforce), invited).unwrap();
    let mut void_invite = None;
    for body in [
        create("Void work"),
        create_bundle("Void bundle", BundleState::Open),
        start_session("coder", task),
        target_moved(golden_commit(8), golden_commit(7)),
        define_agent("void"),
        place_hold(HoldScope::Workforce),
        EventBody::InviteCreated(invited),
    ] {
        let event = unaware
            .builder(joiner.key(), fork_actor.clone(), 8_007)
            .unwrap()
            .sign(&joiner, body)
            .unwrap();
        unaware.receive(event.clone(), Trust::Untrusted).unwrap();
        state.receive(event.clone(), Trust::Untrusted).unwrap();
        void_invite = Some(event);
    }
    let void_invite = void_invite.expect("the invite is the last of them").id();
    let void_member = PrincipalSigner::from_bytes(&[53; 32]).unwrap();
    let void_device = DeviceSigner::from_bytes(&[54; 32]).unwrap();
    let accepted = MemberAccepted {
        invite: void_invite,
        device: void_device.key(),
    };
    let joined = MemberJoined {
        invite: void_invite,
        proof: void_secret
            .prove(child_workforce, void_invite, void_device.key())
            .unwrap(),
        accepted: Signed::sign(&void_member, Some(child_workforce), accepted).unwrap(),
    };
    let joined = unaware
        .builder(
            void_device.key(),
            Actor::Principal(void_member.key()),
            8_008,
        )
        .unwrap()
        .sign(&void_device, EventBody::MemberJoined(joined))
        .unwrap();
    state.receive(joined, Trust::Untrusted).unwrap();
    assert!(!state.is_outdated(), "what is void came after the removal");

    // The new member is an owner for a while, and renames the workforce once more before they
    // hear that they no longer are. Another one is an owner still.
    let founders = fixture.devices[0].key();
    for (now_ms, principal) in [(8_009, new_member.key()), (8_010, fixture.member.key())] {
        let body = owner_added(&state, founders, &fork_founder, now_ms, principal);
        act(&mut state, 0, now_ms, body);
    }
    let body = renamed_by(&state, member_device.key(), &new_member, 8_012, "Void name");
    let void_rename = state
        .builder(
            member_device.key(),
            Actor::Principal(new_member.key()),
            8_012,
        )
        .unwrap()
        .sign(&member_device, body)
        .unwrap();
    let body = owner_removed(&state, founders, &fork_founder, 8_011, new_member.key());
    act(&mut state, 0, 8_011, body);
    state.receive(void_rename, Trust::Untrusted).unwrap();
    // Later they are removed altogether.
    let removed = member_removal(&fork_founder, child_workforce, founders, new_member.key());
    act(&mut state, 0, 8_013, removed);
    state
}

/// A fork that has not yet taken in the history it names: the other variant of its fork state.
pub fn golden_forking_state() -> State {
    let fixture = Fixture::new(2);
    let parent = fixture.state();
    let genesis = fixture.fork(&parent, &fixture.founder, 5_000);
    let mut state = State::new();
    state.receive(genesis, Trust::Untrusted).unwrap();
    state
}

/// A member whose key was removed and replaced goes on, on the device they had: what neither of the
/// other golden states reaches.
pub fn golden_replaced_state() -> State {
    let fixture = Fixture::new(1);
    let (founder, member) = (&fixture.founder, &fixture.member);
    let (laptop, phone) = (&fixture.devices[0], &fixture.member_device);
    let mut state = fixture.state();
    let mut log = vec![fixture.genesis.clone()];
    log.push(fixture.apply_as_member(&mut state, 2_000, define_agent("coder")));
    let removals = [
        removal(founder, fixture.workforce(), laptop.key(), phone.key()),
        member_removal(founder, fixture.workforce(), laptop.key(), member.key()),
    ];
    for (now_ms, body) in (3_000..).zip(removals) {
        log.push(fixture.apply(&mut state, 0, now_ms, body));
    }
    let (body, secret) = replacement_invited_by(&state, founder, member.key(), [6; 32]);
    let invite = fixture.apply(&mut state, 0, 3_002, body);
    log.push(invite.clone());
    let new_key = PrincipalSigner::from_bytes(&[55; 32]).unwrap();
    let joined = fixture.join_member(&state, phone, &new_key, &invite, &secret, 3_003);
    state.receive(joined.clone(), Trust::Untrusted).unwrap();
    log.push(joined);
    state.refold(&log);
    state
}

/// Whether a test that needs more than any sandbox allows (such as a sandbox of its own) is skipped
/// here, saying why: in the nono of a session or a check, which sets this variable. Such a test starts with
/// `if skip_in_sandbox("...") { return; }`.
pub fn skip_in_sandbox(reason: &str) -> bool {
    let in_sandbox = std::env::var_os("NONO_CAP_FILE").is_some();
    if in_sandbox {
        eprintln!("skipped in the sandbox: {reason}");
    }
    in_sandbox
}

/// Whether a test that starts iroh is skipped here, saying why: in a sandbox that refuses the socket
/// iroh watches the network with. `local_udp = true` in the machine config allows it on macOS. Outside a
/// sandbox such a test always runs.
pub fn skip_without_iroh() -> bool {
    use rustix::net::{AddressFamily, SocketType, socket};
    #[cfg(target_os = "linux")]
    let route_socket = AddressFamily::NETLINK;
    #[cfg(not(target_os = "linux"))]
    let route_socket = AddressFamily::ROUTE;
    socket(route_socket, SocketType::RAW, None).is_err()
        && skip_in_sandbox(
            "it refuses the route socket iroh needs, which `local_udp = true` in the machine config allows on macOS",
        )
}

/// The TOML examples of a markdown guide, the fenced blocks marked `toml`, each with the line of
/// the guide it starts at, from 1.
pub fn toml_examples(guide: &str) -> Vec<(usize, String)> {
    let mut examples = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for (index, line) in guide.lines().enumerate() {
        match (&mut current, line.trim_end()) {
            (None, "```toml") => current = Some((index + 1, String::new())),
            (Some(_), "```") => examples.extend(current.take()),
            (Some((_, text)), line) => {
                text.push_str(line);
                text.push('\n');
            }
            (None, _) => {}
        }
    }
    examples
}

#[cfg(test)]
mod tests {
    use crate::identity::Role;
    use crate::state::{ForkState, Joined};

    use super::*;

    /// The golden tests only pin what the golden states hold, so none of it may go missing.
    #[test]
    fn the_golden_state_reaches_every_part_of_the_state() {
        let state = golden_state();
        let workforce = state.workforce.as_ref().unwrap();
        assert!(matches!(workforce.fork, Some(ForkState::Complete { .. })));
        assert!(!workforce.aliases.is_empty());
        assert!(!workforce.profiles.is_empty());
        assert!(!workforce.announcements.is_empty());
        assert!(
            workforce
                .members
                .values()
                .any(|member| matches!(member.joined, Joined::Invite(_)))
        );
        assert!(
            workforce
                .invites
                .values()
                .any(|invite| !invite.redeemed_by.is_empty())
        );
        assert!(!workforce.sessions.is_empty());
        assert!(!workforce.sessions_by_item.is_empty());
        assert!(!workforce.lifted_holds.is_empty());
        assert!(state.refused_events().next().is_some());
        assert!(state.removals().len() > 1);
        assert!(state.former_members().next().is_some());
        assert!(state.void_events().count() > 1);
        assert_ne!(state.name(), Some("Void name"));
        assert!(
            state
                .members()
                .any(|(_, member)| member.role == Role::Owner)
        );
        assert!(!state.void_in_history.is_empty());
        let void = &workforce.void;
        assert!(!void.tasks.is_empty() && !void.bundles.is_empty());
        assert!(!void.sessions.is_empty() && !void.agents.is_empty());
        assert!(!void.invites.is_empty() && !void.holds.is_empty());
        assert!(!void.devices.is_empty() && !void.members.is_empty());
        assert!(!state.holds().is_empty());
        assert!(
            workforce
                .sessions
                .values()
                .any(|session| session.usage().is_some())
        );
        assert!(
            state
                .review_status(
                    state
                        .tasks()
                        .find(|item| item.title() == "Reviewed work")
                        .unwrap()
                        .id()
                )
                .is_some()
        );
        let replaced = golden_replaced_state();
        assert!(!replaced.judgement.successors.is_empty());
        let bindings = &replaced.workforce.as_ref().unwrap().devices;
        assert!(bindings.values().any(|binding| !binding.after.is_empty()));
        let forking = golden_forking_state();
        assert!(matches!(
            forking.workforce.as_ref().unwrap().fork,
            Some(ForkState::TakingIn { .. })
        ));
    }
}
