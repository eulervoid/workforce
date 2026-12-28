//! The core claim of the design: any permutation of an event set, with any duplication, folds to
//! the same state.

use std::collections::{BTreeMap, BTreeSet};

use proptest::prelude::*;

use crate::crdt::SetChange;
use crate::event::{Change, CommentKind, Commented, Event, EventBody, InviteKind, SessionEnded};
use crate::hlc::Hlc;
use crate::id::{EventId, SessionId, TaskId};
use crate::identity::{
    Actor, DeviceKey, DeviceSigner, InviteSigner, PrincipalKey, PrincipalSigner,
};
use crate::item::{Priority, TaskEntry, TaskState};
use crate::name::{Label, Requirement};
use crate::removal::{Removed, SignedRemoval};
use crate::session::{CommitId, EndReason, SessionRole, Verdict};
use crate::state::{Disposition, EventIndex, Joined, State, Trust};
use crate::testing::*;
use crate::usage::Usage;

const DEVICES: usize = 3;

/// The default policy, except that tasks are reviewed by an agent: whether a submission waits for
/// a review depends on which policy a replica has folded.
fn policy_reviewing_tasks() -> String {
    crate::policy::DEFAULT_POLICY_TOML.replace("review = \"manual\"\n", "review = \"light\"\n")
}

/// The default policy, except that tasks go to the principal after the first unsuccessful
/// attempt.
fn policy_without_retries() -> String {
    crate::policy::DEFAULT_POLICY_TOML.replace("recovery = \"standard\"\n", "recovery = \"none\"\n")
}

fn commit(byte: u8) -> CommitId {
    let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
    CommitId::Git(text.parse().unwrap())
}

struct Simulation {
    fixture: Fixture,
    /// Devices that are not bound yet, and the invites that can bind them.
    joiners: Vec<DeviceSigner>,
    invites: Vec<(Event, InviteSigner)>,
    /// Principals that are not members yet, who join with member invites.
    newcomers: Vec<PrincipalSigner>,
    replicas: Vec<State>,
    /// The events of each replica, in the order it applied them.
    logs: Vec<Vec<Event>>,
    authored: Vec<Event>,
    clock: u64,
}

impl Simulation {
    fn new() -> Self {
        let fixture = Fixture::new(DEVICES);
        let replicas = (0..DEVICES).map(|_| fixture.state()).collect();
        let joiners = (0..4)
            .map(|index| DeviceSigner::from_bytes(&[200 + index; 32]).unwrap())
            .collect();
        let newcomers = (0..2)
            .map(|index| PrincipalSigner::from_bytes(&[210 + index; 32]).unwrap())
            .collect();
        Self {
            authored: vec![fixture.genesis.clone()],
            logs: vec![vec![fixture.genesis.clone()]; DEVICES],
            fixture,
            joiners,
            invites: Vec::new(),
            newcomers,
            replicas,
            clock: 2_000,
        }
    }

    /// A millisecond no other event outside `submit_event` was authored at. A joiner binds on
    /// whichever replica it meets, and two of its bindings of one invite from equal heads at equal
    /// times are the same event: a device never authors one event twice.
    fn next_millisecond(&mut self) -> u64 {
        self.clock += 2;
        self.clock / 2
    }

    fn pick_task(&self, device: usize, choice: u8) -> Option<TaskId> {
        let ids: Vec<TaskId> = self.replicas[device]
            .tasks()
            .map(|view| view.id())
            .collect();
        (!ids.is_empty()).then(|| ids[usize::from(choice) % ids.len()])
    }

    fn submit(&mut self, device: usize, body: EventBody) {
        self.submit_event(device, body);
    }

    /// Writes the event on the replica if the policy lets it, and returns its id.
    fn submit_event(&mut self, device: usize, body: EventBody) -> Option<EventId> {
        let actor = self.fixture.founder_actor();
        self.submit_event_as(device, actor, body)
    }

    fn submit_event_as(&mut self, device: usize, actor: Actor, body: EventBody) -> Option<EventId> {
        if self.replicas[device].check_policy(&body).is_err() {
            return None;
        }
        // Wall clocks of different devices drift: sometimes the clock does not advance at all.
        self.clock += 1;
        let event =
            self.fixture
                .author_as(&self.replicas[device], device, actor, self.clock / 2, body);
        self.receive(device, event.clone());
        let id = event.id();
        self.authored.push(event);
        Some(id)
    }

    fn receive(&mut self, device: usize, event: Event) {
        take_in(&mut self.replicas[device], &mut self.logs[device], event);
    }

    /// What is rare, and so has a stream of its own: a device or a member is removed, a member becomes an
    /// owner or no longer is one, or a device that joined writes, also as an owner, on whichever replica
    /// it meets, so that its feed equivocates.
    fn membership_step(&mut self, (operation, first, second, third): (u8, u8, u8, u8)) {
        let on = usize::from(first) % DEVICES;
        if operation % 9 == 8 {
            return self.let_in_again(on, second, third % 2 == 0);
        }
        let state = &self.replicas[on];
        let bound: Vec<DeviceKey> = state.devices().map(|info| info.device).collect();
        let writers: Vec<&DeviceSigner> = self
            .joiners
            .iter()
            .filter(|joiner| bound.contains(&joiner.key()))
            .chain([&self.fixture.devices[on], &self.fixture.member_device])
            .collect();
        let writer = writers[usize::from(second) % writers.len()].clone();
        let principals = [&self.fixture.founder, &self.fixture.member];
        // Not `principal_of`: a device bound to two writes as the one its feed began with.
        let head = state.feeds().get(&writer.key()).map(|feed| feed.head().id);
        let principal = (state.index().principal_after(writer.key(), head)).unwrap();
        let signer = principals
            .into_iter()
            .chain(&self.newcomers)
            .find(|signer| signer.key() == principal)
            .unwrap()
            .clone();
        let target = bound[usize::from(third) % bound.len()];
        let task = self.pick_task(on, third);
        let now_ms = self.clock / 2 + 1;
        let members: Vec<_> = state.members().map(|(principal, _)| *principal).collect();
        let member = members[usize::from(third) % members.len()];
        let former = state.former_members().map(|(principal, _, _)| *principal);
        let former: Vec<_> = former.collect();
        let mut invite_secret = None;
        let body = match (operation % 9, task) {
            (1, _) if third % 4 == 0 => {
                member_removal(&signer, self.fixture.workforce(), writer.key(), member)
            }
            (0 | 1, _) => removal(&signer, self.fixture.workforce(), writer.key(), target),
            (2, Some(task)) => comment(task, &format!("by a joined device {third}")),
            (2 | 3, _) => create(&format!("by a joined device {third}")),
            // Also as members who never were owners, or no longer are where this is written.
            (4, _) => renamed_by(
                state,
                writer.key(),
                &signer,
                now_ms,
                &format!("name {third}"),
            ),
            (5, _) if !former.is_empty() && second % 2 == 0 => {
                let replaced = former[usize::from(third) % former.len()];
                let seed = [(now_ms % 251) as u8; 32];
                let (body, secret) = replacement_invited_by(state, &signer, replaced, seed);
                invite_secret = Some(secret);
                body
            }
            (5, _) => {
                let handle = ["hopper", "lovelace"][usize::from(third) % 2];
                let seed = [(now_ms % 251) as u8; 32];
                let (body, secret) = member_invited_by(state, &signer, handle, seed);
                invite_secret = Some(secret);
                body
            }
            (6, _) => owner_added(state, writer.key(), &signer, now_ms, member),
            (7, _) => owner_removed(state, writer.key(), &signer, now_ms, member),
            (8.., _) => unreachable!("8 is above, and the remainder is below 9"),
        };
        if self.replicas[on].check_policy(&body).is_err() {
            return;
        }
        self.next_millisecond();
        let event = self.replicas[on]
            .builder(writer.key(), Actor::Principal(principal), now_ms)
            .unwrap()
            .sign(&writer, body)
            .unwrap();
        if let Some(secret) = invite_secret {
            self.invites.push((event.clone(), secret));
        }
        self.receive_unchecked(on, event);
    }

    /// The founder removes a device that joined, by itself or as the key of its member, and lets it in
    /// again where they do: other replicas hear of any part of it earlier or later.
    fn let_in_again(&mut self, on: usize, pick: u8, by_itself: bool) {
        let (founder, workforce) = (self.fixture.founder.clone(), self.fixture.workforce());
        let writer = self.fixture.devices[on].clone();
        let state = &self.replicas[on];
        let joined: Vec<(DeviceSigner, PrincipalKey)> = (self.joiners.iter())
            .filter(|joiner| !state.is_removed(joiner.key()))
            .filter_map(|joiner| Some((joiner.clone(), state.principal_of(&joiner.key())?)))
            .collect();
        if joined.is_empty() {
            return;
        }
        let (joiner, principal) = joined[usize::from(pick) % joined.len()].clone();
        let replaces = !by_itself && principal != founder.key();
        let removed = if replaces {
            member_removal(&founder, workforce, writer.key(), principal)
        } else {
            removal(&founder, workforce, writer.key(), joiner.key())
        };
        self.writes_as_founder(on, removed);
        let seed = [(self.next_millisecond() % 251) as u8; 32];
        let state = &self.replicas[on];
        let (invited, secret) = if replaces {
            replacement_invited_by(state, &founder, principal, seed)
        } else {
            device_invited_by(state, &founder, seed)
        };
        let invite = self.writes_as_founder(on, invited);
        self.invites.push((invite.clone(), secret.clone()));
        let now_ms = self.next_millisecond();
        let state = &self.replicas[on];
        let again = if replaces {
            let new_key = PrincipalSigner::from_bytes(&[self.newcomers.len() as u8 + 150; 32]);
            let new_key = new_key.unwrap();
            self.newcomers.push(new_key.clone());
            (self.fixture).join_member(state, &joiner, &new_key, &invite, &secret, now_ms)
        } else {
            bound_by(state, &joiner, &founder, &invite, &secret, now_ms)
        };
        self.receive_unchecked(on, again);
    }

    fn writes_as_founder(&mut self, on: usize, body: EventBody) -> Event {
        let now_ms = self.next_millisecond();
        let event = self.fixture.author(&self.replicas[on], on, now_ms, body);
        self.receive_unchecked(on, event.clone());
        event
    }

    /// Runs `operations`, with those on the membership spread among them.
    fn run(&mut self, operations: &[Operation], membership: &[Operation]) {
        let spacing = operations.len() / (membership.len() + 1) + 1;
        let mut membership = membership.iter();
        for (index, operation) in operations.iter().enumerate() {
            self.step(*operation);
            if index % spacing == spacing - 1
                && let Some(operation) = membership.next()
            {
                self.membership_step(*operation);
            }
        }
        for operation in membership {
            self.membership_step(*operation);
        }
    }

    /// Takes in an event that is valid whatever the policy says, as an invite or a binding.
    fn receive_unchecked(&mut self, device: usize, event: Event) {
        self.receive(device, event.clone());
        self.authored.push(event);
    }

    fn sync(&mut self, from: usize, to: usize) {
        if from == to {
            return;
        }
        let missing: Vec<Event> = self
            .authored
            .iter()
            .filter(|event| self.replicas[from].contains(&event.id()))
            .cloned()
            .collect();
        for event in missing {
            self.receive(to, event);
        }
    }

    fn step(&mut self, (device, operation, first, second): (u8, u8, u8, u8)) {
        let device = usize::from(device) % DEVICES;
        let item = self.pick_task(device, first);
        let other = self.pick_task(device, second);
        let label = Label::new(format!("l{}", second % 3)).unwrap();
        match (operation % 22, item) {
            (0 | 1, _) => {
                let body = match other {
                    Some(target) => format!("see #{}", crate::id::HashId::short(&target)),
                    None => String::new(),
                };
                self.submit(device, create_with_body(&format!("item {first}"), &body));
            }
            (2, Some(item)) => {
                self.submit(device, edit(item, Change::Title(format!("title {second}"))))
            }
            (3, Some(item)) => self.submit(
                device,
                edit(
                    item,
                    Change::Body(format!(
                        "body {second} @coder\n\n- [ ] step {}\n- [x] step {}",
                        second % 2,
                        2 + second % 2
                    )),
                ),
            ),
            (4, Some(item)) => {
                let priority = Some([Priority::P0, Priority::P2][usize::from(second) % 2]);
                self.submit(device, edit(item, Change::Priority(priority)));
            }
            (5, Some(item)) => {
                self.submit(device, edit(item, Change::Labels(SetChange::Add(label))))
            }
            (6, Some(item)) => {
                let removal = match self.replicas[device].task(item) {
                    Some(TaskEntry::Live(live)) => live.labels().removal(&label),
                    _ => return,
                };
                self.submit(device, edit(item, Change::Labels(removal)));
            }
            (7, Some(item)) => {
                let requirement = Requirement::new(format!("r{}", second % 2)).unwrap();
                self.submit(
                    device,
                    edit(item, Change::Requires(SetChange::Add(requirement))),
                );
            }
            (8 | 9, Some(item)) => {
                let state = TaskState::ALL[usize::from(second) % TaskState::ALL.len()];
                self.submit(device, moved(item, state));
            }
            (10, Some(item)) => {
                if let Some(target) = other {
                    self.submit(device, depends_on(item, target));
                }
            }
            (11, Some(item)) if second % 2 == 1 => {
                if let Some(target) = other {
                    let removal = match self.replicas[device].task(item) {
                        Some(TaskEntry::Live(live)) => live.depends_on().removal(&target),
                        _ => return,
                    };
                    self.submit(
                        device,
                        EventBody::TaskLinked(crate::event::TaskLinked {
                            task: item,
                            depends_on: removal,
                        }),
                    );
                }
            }
            (11, _) => {
                // Link the reverse of an edge another device made: a concurrent cycle once merged.
                let other_device = (device + 1 + usize::from(first) % (DEVICES - 1)) % DEVICES;
                let reverse = self.replicas[other_device]
                    .live_tasks()
                    .flat_map(|item| {
                        item.depends_on()
                            .values()
                            .map(|target| (item.id(), *target))
                            .collect::<Vec<_>>()
                    })
                    .find(|(from, to)| {
                        self.replicas[device].task(*from).is_some()
                            && self.replicas[device].task(*to).is_some()
                            && !self.replicas[device].dependency_graph().reaches(*from, *to)
                    });
                if let Some((from, to)) = reverse {
                    self.submit(device, depends_on(to, from));
                }
            }
            (12, Some(_)) => {
                let eligible: Vec<TaskId> = self.replicas[device]
                    .tasks()
                    .filter(|view| match view {
                        TaskEntry::Live(item) if second % 2 == 0 => item.state().is_terminal(),
                        TaskEntry::Archived(_) => second % 2 == 1,
                        TaskEntry::Live(_) => false,
                    })
                    .map(|view| view.id())
                    .collect();
                if let Some(item) = eligible.get(usize::from(first) % eligible.len().max(1)) {
                    let body = if second % 2 == 0 {
                        archive(*item)
                    } else {
                        unarchive(*item)
                    };
                    self.submit(device, body);
                }
            }
            (13, Some(item)) if second % 2 == 0 => {
                let steps: Vec<_> = match self.replicas[device].task(item) {
                    Some(TaskEntry::Live(live)) => {
                        live.body().steps().map(|step| step.id).collect()
                    }
                    _ => return,
                };
                if let Some(step) = steps.get(usize::from(first) % steps.len().max(1)) {
                    let change = Change::StepDone {
                        step: *step,
                        done: second % 4 == 0,
                    };
                    self.submit(device, edit(item, change));
                }
            }
            (13, Some(item)) => {
                // A work session of this device on the item names where its branch is.
                let working = self.replicas[device]
                    .live_sessions()
                    .find(|session| {
                        session.task() == item
                            && session.role() == SessionRole::Work
                            && session.device() == self.fixture.devices[device].key()
                    })
                    .map(|session| session.actor());
                match working {
                    Some(actor) => {
                        let body = EventBody::Commented(Commented {
                            head: Some(commit(first % 3)),
                            ..Commented::plain(item.into(), format!("step {second} done"))
                        });
                        self.submit_event_as(device, actor, body);
                    }
                    None => self.submit(device, comment(item, &format!("note {second} @ada"))),
                }
            }
            (14, Some(item)) if second % 4 == 3 => {
                let coder = crate::name::AgentName::new("coder").unwrap();
                if self.replicas[device]
                    .agent(&coder, self.fixture.founder.key())
                    .is_some()
                {
                    let started = self.submit_event(device, start_session("coder", item));
                    if let Some(session) = started {
                        self.submit(device, moved_by(item, TaskState::Active, session.into()));
                    }
                }
            }
            (14, _) if second % 4 == 2 => {
                let live: Vec<_> = self.replicas[device]
                    .live_sessions()
                    .map(|session| session.id())
                    .collect();
                if !live.is_empty() {
                    let session = live[usize::from(first) % live.len()];
                    let reason = [
                        EndReason::Released,
                        EndReason::Failed,
                        EndReason::Cancelled,
                        EndReason::Submitted,
                        EndReason::Outclaimed,
                    ][usize::from(first) % 5];
                    let this_device = self.fixture.devices[device].key();
                    if let Some(folded) = self.replicas[device].session(session)
                        && folded.role() == SessionRole::Work
                    {
                        let item = folded.task();
                        self.submit(device, moved_by(item, TaskState::Open, session));
                    }
                    match self.replicas[device].session(session) {
                        // The daemon of the device names the head of a session it runs.
                        Some(folded)
                            if folded.role() == SessionRole::Work
                                && folded.device() == this_device =>
                        {
                            self.submit(
                                device,
                                end_session_at(session, reason, commit(second % 3)),
                            );
                        }
                        Some(folded) if folded.device() == this_device => {
                            self.submit(device, end_session(session, reason));
                        }
                        // Another device's session it takes over, as after its lease ran out.
                        Some(_) | None => {
                            let daemon = Actor::Daemon(self.fixture.founder.key());
                            let body = end_session(session, EndReason::LeaseExpired);
                            self.submit_event_as(device, daemon, body);
                        }
                    }
                }
            }
            (14, _) if second % 4 == 1 && first % 4 == 3 => {
                // A daemon counts one of the first sessions, so that most get counted again, by
                // the same device or concurrently by another.
                let sessions: Vec<_> = self.replicas[device]
                    .sessions()
                    .map(|session| session.id())
                    .take(2)
                    .collect();
                if !sessions.is_empty() {
                    let session = sessions[usize::from(second) % sessions.len()];
                    let daemon = Actor::Daemon(self.fixture.founder.key());
                    let counted = usage(u32::from(first), u64::from(second));
                    self.submit_event_as(device, daemon, count_usage(session, counted));
                }
            }
            (14, _) if second % 4 == 1 => {
                let items: Vec<_> = self.replicas[device]
                    .sessions()
                    .map(|session| session.task())
                    .collect();
                if !items.is_empty() {
                    let item = items[usize::from(first) % items.len()];
                    self.submit(device, comment(item, &format!("report {second}")));
                }
            }
            (14, _) => match second % 3 {
                0 => self.submit(device, define_agent("coder")),
                1 if first % 5 == 4 => {
                    // The clock that `submit_event` will read after counting up.
                    #[allow(clippy::manual_div_ceil)]
                    let body = self.fixture.rename(
                        &self.replicas[device],
                        device,
                        (self.clock + 1) / 2,
                        &self.fixture.founder,
                        &format!("renamed by {device}"),
                    );
                    self.submit(device, body);
                }
                1 => {
                    let source = match first % 3 {
                        0 => policy_reviewing_tasks(),
                        1 => policy_without_retries(),
                        _ => crate::policy::DEFAULT_POLICY_TOML.to_string(),
                    };
                    // The clock that `submit_event` will read after counting up.
                    #[allow(clippy::manual_div_ceil)]
                    let body = self.fixture.policy_set(
                        &self.replicas[device],
                        device,
                        (self.clock + 1) / 2,
                        &self.fixture.founder,
                        &source,
                    );
                    self.submit(device, body);
                }
                _ => self.sync(usize::from(first) % DEVICES, device),
            },
            (15, Some(item)) => {
                let body = if second % 2 == 0 {
                    blocker(item, &format!("blocked {second}"))
                } else {
                    change_request(item, &format!("change {second}"))
                };
                self.submit(device, body);
            }
            (16, Some(item)) => {
                if second % 4 == 0 {
                    self.submit(device, draft_read(item));
                    return;
                }
                let open: Vec<_> = match self.replicas[device].task(item) {
                    Some(TaskEntry::Live(live)) => live
                        .item()
                        .open_comments()
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect(),
                    _ => return,
                };
                if !open.is_empty() {
                    let target = open[usize::from(first) % open.len()];
                    self.submit(device, resolving(item, "done", &[target]));
                } else if let Some(TaskEntry::Live(live)) = self.replicas[device].task(item) {
                    // Marks the mentions read up to one of the comments, as a principal does.
                    let comments: Vec<_> = live.item().comments().keys().copied().collect();
                    if !comments.is_empty() {
                        let up_to = comments[usize::from(second) % comments.len()];
                        self.submit(device, mentions_read(item, up_to));
                    }
                }
            }
            (17, Some(item)) => {
                // As the daemon writes a submission: the item moves to review, then the session ends.
                let coder = crate::name::AgentName::new("coder").unwrap();
                if self.replicas[device]
                    .agent(&coder, self.fixture.founder.key())
                    .is_none()
                {
                    return;
                }
                let Some(session) = self.submit_event(device, start_session("coder", item)) else {
                    return;
                };
                self.submit(device, moved(item, TaskState::Review));
                self.submit(device, submit_session(session.into(), commit(second % 2)));
            }
            (18, Some(item)) => {
                let Some((submitted, _)) = self.replicas[device].submission(item) else {
                    return;
                };
                // Only some verdicts are valid at a time: ask for changes when there are requests.
                let changes_requested = match self.replicas[device].task(item) {
                    Some(TaskEntry::Live(live)) => live
                        .item()
                        .open_comments()
                        .iter()
                        .any(|(_, comment)| comment.kind == CommentKind::ChangeRequest),
                    _ => return,
                };
                let kind = match (changes_requested, second % 4) {
                    (_, 0) => Verdict::Escalate,
                    (true, _) => Verdict::RequestChanges,
                    (false, _) => Verdict::Approve,
                };
                self.submit(device, verdict(item, submitted, kind));
            }
            (19, _) if second % 2 == 0 && device == 0 => {
                let now_ms = self.next_millisecond();
                // Member invites share a handle now and then, as one that leaked would.
                let (invite, secret) = match first % 3 {
                    0 => {
                        let handle = ["hopper", "lovelace"][usize::from(first / 3) % 2];
                        self.fixture
                            .member_invite(&self.replicas[0], handle, now_ms, 99_000)
                    }
                    _ => self.fixture.invite(&self.replicas[0], now_ms, 99_000),
                };
                self.receive_unchecked(0, invite.clone());
                self.invites.push((invite, secret));
            }
            (19, _) => {
                // Devices redeem invites on whichever replica knows them: concurrently, one
                // device may be bound twice, also to two principals, one invite may bind two devices, and one principal
                // may join twice or two principals with one handle.
                let now_ms = self.next_millisecond();
                let is_bound_on = |replica: &State, joiner: &DeviceSigner| {
                    let workforce = replica.workforce.as_ref().unwrap();
                    workforce.admitted_principal_of(&joiner.key()).is_some()
                };
                // Rather one that joined where this replica has not heard of it yet.
                let joined_elsewhere = self.joiners.iter().find(|joiner| {
                    !is_bound_on(&self.replicas[device], joiner)
                        && (self.replicas.iter()).any(|replica| is_bound_on(replica, joiner))
                });
                let joiner = joined_elsewhere
                    .unwrap_or(&self.joiners[usize::from(first) % self.joiners.len()]);
                let known: Vec<_> = self
                    .invites
                    .iter()
                    .filter(|(invite, _)| self.replicas[device].contains(&invite.id()))
                    .collect();
                // Only a removed device joins again, also with an invite from before the removal.
                let workforce = self.replicas[device].workforce.as_ref().unwrap();
                let is_in = is_bound_on(&self.replicas[device], joiner)
                    && !self.replicas[device].is_removed(joiner.key());
                if known.is_empty() || is_in {
                    return;
                }
                let (invite, secret) = known[usize::from(second) % known.len()];
                let EventBody::InviteCreated(signed) = &invite.content.body else {
                    unreachable!("an invite is an `InviteCreated`")
                };
                let newcomer = &self.newcomers[usize::from(first / 4) % self.newcomers.len()];
                let replica = &self.replicas[device];
                let redeemed = match &signed.statement.kind {
                    InviteKind::Device => {
                        self.fixture.bind(replica, joiner, invite, secret, now_ms)
                    }
                    InviteKind::Member { .. } | InviteKind::Replacement { .. } => {
                        if workforce.admits_member(&newcomer.key()) {
                            return;
                        }
                        self.fixture
                            .join_member(replica, joiner, newcomer, invite, secret, now_ms)
                    }
                };
                self.receive_unchecked(device, redeemed);
            }
            (20, _) => {
                // A move of the target onto what this replica thinks its tip is, or onto an
                // older one: concurrent moves fork, and a few go round in a circle.
                let onto = match (
                    second % 3,
                    self.replicas[device].target_commit(&main_branch()),
                ) {
                    (0, _) | (_, None) => commit(10 + first % 4),
                    (_, Some(tip)) => tip,
                };
                // Tips the log never moves to, where chains start, and commits moves make.
                let moved_to = commit(20 + (first ^ second) % 40);
                let daemon = Actor::Daemon(self.fixture.founder.key());
                let body = match item {
                    Some(item) if first % 2 == 0 => {
                        merged_onto(item, commit(second % 2), moved_to, onto)
                    }
                    Some(_) | None => target_moved(moved_to, onto),
                };
                self.submit_event_as(device, daemon, body);
            }
            (21, Some(item)) => {
                let daemon = Actor::Daemon(self.fixture.founder.key());
                self.submit_event_as(device, daemon, merge_claimed(item, commit(second % 2)));
            }
            _ => {}
        }
        if operation % 16 == 15 {
            self.sync(usize::from(first) % DEVICES, usize::from(second) % DEVICES);
        }
    }
}

/// The name the latest rename by stamp gave the workforce.
fn latest_name(events: &[Event]) -> String {
    events
        .iter()
        .filter_map(|event| {
            let EventBody::WorkforceRenamed(signed) = &event.content.body else {
                return None;
            };
            Some(((event.content.hlc, event.id()), &signed.statement.name))
        })
        .max()
        .map(|(_, name)| name.clone())
        .expect("the history has renames")
}

/// What the latest count by stamp of each counted session says it used.
fn latest_usages(events: &[Event]) -> BTreeMap<SessionId, Usage> {
    let mut latest: BTreeMap<SessionId, ((Hlc, EventId), &Usage)> = BTreeMap::new();
    for event in events {
        let EventBody::SessionUsage(counted) = &event.content.body else {
            continue;
        };
        let stamp = (event.content.hlc, event.id());
        let entry = latest
            .entry(counted.session)
            .or_insert((stamp, &counted.usage));
        if stamp > entry.0 {
            *entry = (stamp, &counted.usage);
        }
    }
    latest
        .into_iter()
        .map(|(session, (_, usage))| (session, usage.clone()))
        .collect()
}

/// Deterministic Fisher-Yates driven by xorshift, so the shuffle is reproducible from a seed.
fn shuffled<T: Clone>(items: &[T], mut seed: u64) -> Vec<T> {
    let mut result = items.to_vec();
    seed |= 1;
    for index in (1..result.len()).rev() {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        result.swap(index, (seed % (index as u64 + 1)) as usize);
    }
    result
}

/// Receives the event as a store does: `log` gets what was applied, and the state is folded again
/// from it when a removal asks for that.
fn take_in(state: &mut State, log: &mut Vec<Event>, event: Event) {
    let received = state
        .receive(event, Trust::Stored)
        .expect("an event authored on a valid view is valid in any order");
    assert_eq!(received.rejected, []);
    log.extend(received.applied);
    if state.is_outdated() {
        state.refold(log.iter());
    }
}

fn fold(events: impl IntoIterator<Item = Event>) -> State {
    let mut state = State::new();
    let mut log = Vec::new();
    for event in events {
        take_in(&mut state, &mut log, event);
    }
    assert_eq!(
        state.pending_events().count(),
        0,
        "nothing may stay pending"
    );
    state
}

fn causal_order(events: &[Event]) -> Vec<Event> {
    let mut sorted = events.to_vec();
    sorted.sort_by_key(|event| (event.content.hlc, event.id()));
    sorted
}

/// `PROPTEST_CASES=10000 cargo test --release` for the exit-criterion run. The seed is fixed
/// so that a default run is reproducible; `PROPTEST_RNG_SEED=<n>` explores other histories.
fn config() -> ProptestConfig {
    let mut config = ProptestConfig::default();
    if std::env::var_os("PROPTEST_CASES").is_none() {
        config.cases = 128;
    }
    if std::env::var_os("PROPTEST_RNG_SEED").is_none() {
        config.rng_seed = proptest::test_runner::RngSeed::Fixed(0x5EED);
    }
    config
}

type Operation = (u8, u8, u8, u8);

fn operations() -> impl Strategy<Value = Vec<Operation>> {
    prop::collection::vec(any::<Operation>(), 1..60)
}

fn membership() -> impl Strategy<Value = Vec<Operation>> {
    prop::collection::vec(any::<Operation>(), 0..24)
}

fn causal_past(by_id: &BTreeMap<EventId, &Event>, of: EventId) -> BTreeSet<EventId> {
    let mut past = BTreeSet::new();
    let mut waiting = vec![of];
    while let Some(id) = waiting.pop() {
        if past.insert(id) {
            waiting.extend(by_id[&id].causal_parents());
        }
    }
    past
}

/// The renames and member invites of others than the founder that were written without the role of
/// an owner, worked out from the events and from which owner changes are `void`: a removal from the
/// role that neither saw the event, nor was seen by an addition the event had seen.
fn written_out_of_role(
    events: &[Event],
    founder: PrincipalKey,
    void: &BTreeSet<EventId>,
) -> BTreeSet<EventId> {
    let by_id: BTreeMap<EventId, &Event> = events.iter().map(|event| (event.id(), event)).collect();
    let counting = |event: &&Event| !void.contains(&event.id());
    let additions = |principal: PrincipalKey| {
        events.iter().filter(counting).filter(move |event| {
            matches!(&event.content.body, EventBody::OwnerAdded(signed) if signed.statement.principal == principal)
        })
    };
    let removals = |principal: PrincipalKey| {
        events.iter().filter(counting).filter(move |event| {
            matches!(&event.content.body, EventBody::OwnerRemoved(signed) if signed.statement.principal == principal)
        })
    };
    events
        .iter()
        .filter_map(|event| Some((event.id(), event.content.body.signed_as_owner()?.signer)))
        .filter(|(_, signer)| *signer != founder)
        .filter(|(id, signer)| {
            let past = causal_past(&by_id, *id);
            !additions(*signer)
                .filter(|addition| past.contains(&addition.id()))
                .any(|addition| {
                    let before_addition = causal_past(&by_id, addition.id());
                    removals(*signer).all(|removal| {
                        before_addition.contains(&removal.id())
                            || causal_past(&by_id, removal.id()).contains(id)
                    })
                })
        })
        .map(|(id, _)| id)
        .collect()
}

/// Whether `removed` wrote `event`: the device, or any device as the member.
fn is_by(event: &Event, removed: Removed) -> bool {
    match removed {
        Removed::Device(device) => event.content.author == device,
        Removed::Member(principal) => event.content.actor.principal() == principal,
    }
}

/// The latest join in the feed of `event` up to it, itself if it is one.
fn latest_join<'a>(by_id: &BTreeMap<EventId, &'a Event>, event: &'a Event) -> Option<&'a Event> {
    let before = |event: &&'a Event| (event.content.prev).map(|prev| by_id[&prev]);
    std::iter::successors(Some(event), before)
        .find(|event| event.content.body.redeemed_invite().is_some())
}

/// The events that are not in the causal past of every removal of their author, as a device or as a
/// member, worked out from the events alone. A device joins again with an invite that had seen its removal. The removals that `counting` names are left out: they count though void.
fn written_after_removal(events: &[Event], counting: &BTreeSet<EventId>) -> BTreeSet<EventId> {
    let by_id: BTreeMap<EventId, &Event> = events.iter().map(|event| (event.id(), event)).collect();
    let mut unseen = BTreeSet::new();
    for removal in counting {
        let past = causal_past(&by_id, *removal);
        let signed = SignedRemoval::of(&by_id[removal].content.body).expect("it is a removal");
        let let_in_again = |event: &Event| {
            matches!(signed.removes(), Removed::Device(_))
                && latest_join(&by_id, event)
                    .and_then(|join| join.content.body.redeemed_invite())
                    .is_some_and(|invite| causal_past(&by_id, invite).contains(removal))
        };
        let of_removed = |event: &&Event| is_by(event, signed.removes()) && !let_in_again(event);
        let ids = events.iter().filter(of_removed).map(Event::id);
        unseen.extend(ids.filter(|id| !past.contains(id) && !counting.contains(id)));
    }
    unseen
}

fn void_events(state: &State) -> BTreeSet<EventId> {
    (state.void_events())
        .flat_map(|(_, events)| events.iter().copied())
        .collect()
}

proptest! {
    #![proptest_config(config())]

    #[test]
    fn every_permutation_folds_to_the_same_state(operations in operations(), membership in membership(), seeds in prop::array::uniform3(any::<u64>())) {
        let mut simulation = Simulation::new();
        simulation.run(&operations, &membership);
        let reference = fold(causal_order(&simulation.authored));

        for seed in seeds {
            let permuted = fold(shuffled(&simulation.authored, seed));
            prop_assert_eq!(&permuted, &reference);
        }

        // An event written after its author's removal is void, and so is one of a device that
        // joined after the removal of whoever invited it.
        let counting = reference.removals().iter().map(|removal| removal.stamp.id).collect();
        let founder = simulation.fixture.founder.key();
        let void = void_events(&reference);
        let unseen = written_after_removal(&simulation.authored, &counting);
        prop_assert!(unseen.is_subset(&void));
        let by_id: BTreeMap<EventId, &Event> =
            simulation.authored.iter().map(|event| (event.id(), event)).collect();
        let joined_void = |event: &Event| {
            latest_join(&by_id, event).is_some_and(|join| void.contains(&join.id()))
        };
        let is_of_removed = |event: &Event| {
            reference.removals().iter().any(|removal| is_by(event, removal.removes()))
        };
        let of_removed = simulation.authored.iter().filter(|event| {
            is_of_removed(event) && void.contains(&event.id())
        });
        for event in of_removed {
            let body = &event.content.body;
            let as_member_or_owner = if let EventBody::DeviceRemoved(signed) = body {
                Some(signed.signer)
            } else {
                body.signed_as_owner().map(|statement| statement.signer)
            };
            let may_be_out_of_role = as_member_or_owner.is_some_and(|signer| signer != founder);
            prop_assert!(joined_void(event) || may_be_out_of_role || unseen.contains(&event.id()));
        }

        // What was written as an owner without the role is void, and nothing else of who was not
        // removed and joined with an invite that counts.
        let out_of_role = written_out_of_role(&simulation.authored, founder, &void);
        prop_assert!(out_of_role.is_subset(&void));
        for event in simulation.authored.iter().filter(|event| void.contains(&event.id())) {
            let may_write = !is_of_removed(event) && !joined_void(event);
            let is_removal = SignedRemoval::of(&event.content.body).is_some();
            prop_assert!(!may_write || is_removal || out_of_role.contains(&event.id()));
        }

        // Folding everything again changes nothing.
        let mut refolded = reference.clone();
        refolded.refold(&causal_order(&simulation.authored));
        prop_assert_eq!(&refolded, &reference);

        // Duplicate delivery changes nothing.
        let mut doubled = shuffled(&simulation.authored, seeds[0]);
        doubled.extend(shuffled(&simulation.authored, seeds[1]));
        let mut state = State::new();
        let mut log = Vec::new();
        for event in doubled {
            take_in(&mut state, &mut log, event);
        }
        prop_assert_eq!(&state, &reference);
        for event in &simulation.authored {
            prop_assert_eq!(
                state.receive(event.clone(), Trust::Stored).unwrap().disposition,
                Disposition::Duplicate
            );
        }

        // Replicas that exchange everything converge on the same state.
        for from in 0..DEVICES {
            for to in 0..DEVICES {
                simulation.sync(from, to);
            }
        }
        for from in 0..DEVICES {
            for to in 0..DEVICES {
                simulation.sync(from, to);
            }
        }
        for replica in &simulation.replicas {
            prop_assert_eq!(replica, &reference);
        }

        // The derived views agree as well.
        prop_assert_eq!(reference.target_commit(&main_branch()), simulation.replicas[1].target_commit(&main_branch()));
        let graph = reference.dependency_graph();
        let other = simulation.replicas[1].dependency_graph();
        prop_assert_eq!(graph.ignored(), other.ignored());
        let ids: BTreeSet<EventId> = simulation.authored.iter().map(Event::id).collect();
        prop_assert_eq!(ids.len(), simulation.authored.len());
    }

    #[test]
    fn snapshots_round_trip(operations in operations(), membership in membership()) {
        let mut simulation = Simulation::new();
        simulation.run(&operations, &membership);
        let state = fold(causal_order(&simulation.authored));
        let bytes = postcard::to_stdvec(&(&state, state.index())).unwrap();
        let (restored, index): (State, EventIndex) = postcard::from_bytes(&bytes).unwrap();
        prop_assert_eq!(restored.with_index(index), Some(state));
    }
}

/// Over many generated histories: devices are removed, at the same time as well, what they wrote is
/// void, and so is what others joined to write and what was written as an owner without the role.
/// Devices bound to two principals write as the one that is not theirs by the earliest binding.
#[test]
fn the_generator_exercises_removals() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 24) as u8
    };
    let (mut void, mut void_removals, mut mutual, mut joined_void, mut equivocated) =
        (0, 0, 0, 0, 0);
    let (mut as_owner, mut out_of_role, mut as_later_bound) = (0, 0, 0);
    let (mut members_removed, mut void_of_members) = (0, 0);
    let (mut let_in_again, mut replaced) = (0, 0);
    for _ in 0..200 {
        let mut some = |count: usize| -> Vec<Operation> {
            (0..count)
                .map(|_| (next(), next(), next(), next()))
                .collect()
        };
        let (operations, membership) = (some(60), some(24));
        let mut simulation = Simulation::new();
        simulation.run(&operations, &membership);
        let state = fold(causal_order(&simulation.authored));
        let of_void = void_events(&state);
        void += of_void.len();
        let founder = simulation.fixture.founder.key();
        let without_role = written_out_of_role(&simulation.authored, founder, &of_void).len();
        out_of_role += without_role;
        as_owner += (simulation.authored.iter())
            .filter_map(|event| event.content.body.signed_as_owner())
            .filter(|statement| statement.signer != founder)
            .count()
            - without_role;
        as_later_bound += (simulation.authored.iter())
            .filter(|event| event.content.seq > 1)
            .filter(|event| {
                (state.principal_of(&event.content.author))
                    .is_some_and(|principal| principal != event.content.actor.principal())
            })
            .count();
        void_removals += simulation
            .authored
            .iter()
            .filter(|event| SignedRemoval::of(&event.content.body).is_some())
            .filter(|event| of_void.contains(&event.id()))
            .count();
        let removals = state.removals();
        mutual += usize::from(removals.iter().any(|one| {
            removals.iter().any(|other| {
                one.removes() == Removed::Device(other.signed.written_by())
                    && other.removes() == Removed::Device(one.signed.written_by())
            })
        }));
        members_removed += state.former_members().count();
        replaced += (state.members())
            .map(|(principal, _)| state.replaced_keys(*principal).count())
            .sum::<usize>();
        let_in_again += (state.removals().iter())
            .filter(|removal| match removal.removes() {
                Removed::Device(device) => !state.is_removed(device),
                Removed::Member(_) => false,
            })
            .count();
        void_of_members += (simulation.authored.iter())
            .filter(|event| of_void.contains(&event.id()))
            .filter(|event| (state.removal_of_member(event.content.actor.principal())).is_some())
            .count();
        joined_void += (state.void_events())
            .filter(|(device, _)| state.principal_of(device).is_none())
            .count();
        equivocated += (state.equivocations())
            .filter(|(device, _)| state.removal_of(*device).is_some())
            .count();
    }
    assert!(
        [
            void,
            void_removals,
            mutual,
            joined_void,
            equivocated,
            as_owner,
            out_of_role,
            as_later_bound,
            members_removed,
            void_of_members,
            let_in_again,
            replaced
        ]
        .iter()
        .all(|count| *count > 3),
        "{void} void events, {void_removals} void removals, {mutual} histories with devices that \
         removed each other, {joined_void} devices joined after a removal, {equivocated} removed \
         devices with an equivocated feed, {as_owner} acts of owners, {out_of_role} of who was \
         none, {as_later_bound} events of devices as whom a later binding made them, \
         {members_removed} removed members, {void_of_members} void events of theirs, \
         {let_in_again} devices let in again, {replaced} replaced keys"
    );
}

#[test]
fn the_generator_exercises_real_histories() {
    let mut simulation = Simulation::new();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 24) as u8
    };
    for _ in 0..3000 {
        let operation = (next(), next(), next(), next());
        simulation.step(operation);
    }
    for from in 0..DEVICES {
        for to in 0..DEVICES {
            simulation.sync(from, to);
        }
    }
    let state = &simulation.replicas[0];
    let archive_events = simulation
        .authored
        .iter()
        .filter(|event| matches!(event.content.body, EventBody::ItemArchived(_)))
        .count();
    let transitions = simulation
        .authored
        .iter()
        .filter(|event| matches!(event.content.body, EventBody::TaskMoved(_)))
        .count();
    assert!(transitions > 30);
    let archived = state
        .tasks()
        .filter(|view| matches!(view, TaskEntry::Archived(_)))
        .count();
    let graph = state.dependency_graph();
    assert!(
        simulation.authored.len() > 250,
        "{} events",
        simulation.authored.len()
    );
    assert!(state.tasks().count() > 20);
    let unarchive_events = simulation
        .authored
        .iter()
        .filter(|event| matches!(event.content.body, EventBody::ItemUnarchived(_)))
        .count();
    assert!(
        archive_events > 3 && unarchive_events > 0,
        "{archive_events} archives, {unarchive_events} unarchives"
    );
    assert!(
        state
            .live_tasks()
            .any(|item| item.depends_on().values().count() > 0)
    );
    assert!(
        state
            .live_tasks()
            .any(|item| item.labels().values().count() > 0)
    );
    assert!(!graph.ignored().is_empty(), "concurrent cycles occur");
    assert!(
        state.sessions().any(|session| session.is_live())
            && state.sessions().any(|session| !session.is_live()),
        "{} sessions",
        state.sessions().count()
    );
    let count = |matches: fn(&EventBody) -> bool| {
        simulation
            .authored
            .iter()
            .filter(|event| matches(&event.content.body))
            .count()
    };
    let reviews = count(|body| matches!(body, EventBody::Reviewed(_)));
    let requests = count(
        |body| matches!(body, EventBody::Reviewed(review) if review.verdict == Verdict::RequestChanges),
    );
    let resolving =
        count(|body| matches!(body, EventBody::Commented(comment) if !comment.resolves.is_empty()));
    let bindings = count(|body| matches!(body, EventBody::DeviceBound(_)));
    let joined = state
        .members()
        .filter(|(_, member)| matches!(member.joined, Joined::Invite(_)))
        .count();
    assert!(joined > 0, "no member joined");
    let submissions = count(
        |body| matches!(body, EventBody::SessionEnded(ended) if matches!(ended.reason, EndReason::Submitted)),
    );
    let lost_moves = state
        .target_moves(&main_branch())
        .filter(|step| state.move_lost(step.event()))
        .count();
    let claims = count(|body| matches!(body, EventBody::MergeClaimed(_)));
    assert!(
        state.target_commit(&main_branch()).is_some() && lost_moves > 0 && claims > 0,
        "{lost_moves} lost moves, {claims} merge claims"
    );
    let reads = count(|body| matches!(body, EventBody::MentionsRead(_)));
    assert!(reads > 1, "{reads} marks of mentions read");
    let drafts_read = count(|body| matches!(body, EventBody::DraftRead(_)));
    assert!(drafts_read > 1, "{drafts_read} marks of drafts read");
    let renames = count(|body| matches!(body, EventBody::WorkforceRenamed(_)));
    assert!(renames > 1, "{renames} renames");
    assert_eq!(
        Some(latest_name(&simulation.authored).as_str()),
        state.name()
    );
    let counts = count(|body| matches!(body, EventBody::SessionUsage(_)));
    let usages = latest_usages(&simulation.authored);
    assert!(
        counts > usages.len() && !usages.is_empty(),
        "{counts} counts of {} sessions",
        usages.len()
    );
    let folded: BTreeMap<SessionId, Usage> = state
        .sessions()
        .filter_map(|session| Some((session.id(), session.usage()?.clone())))
        .collect();
    assert_eq!(folded, usages);
    let heads = count(|body| {
        matches!(
            body,
            EventBody::Commented(Commented { head: Some(_), .. })
                | EventBody::SessionEnded(SessionEnded { head: Some(_), .. })
        )
    });
    assert!(
        requests > 0
            && reviews > requests
            && resolving > 0
            && bindings > 0
            && submissions > 0
            && heads > 0,
        "{reviews} reviews, {requests} requesting changes, {resolving} resolving, {bindings} bindings, {submissions} submissions, {heads} heads"
    );
    eprintln!(
        "events={} items={} archived={} ignored_edges={}",
        simulation.authored.len(),
        state.tasks().count(),
        archived,
        graph.ignored().len()
    );
}

#[test]
fn a_draft_marked_read_on_two_devices_is_read_once_whatever_order_the_marks_arrive_in() {
    let fixture = Fixture::new(2);
    let mut first_device = fixture.state();
    let mut authored = vec![fixture.genesis.clone()];
    authored.push(fixture.apply(&mut first_device, 0, 2_000, define_agent("coder")));
    let created = fixture.apply(&mut first_device, 0, 2_001, create("work"));
    let task = TaskId::from(created.id());
    authored.push(created);
    let started = fixture.apply(&mut first_device, 0, 2_002, start_session("coder", task));
    let agent = fixture.agent_actor("coder", started.id().into());
    authored.push(started);
    let drafted = fixture.author_as(
        &first_device,
        0,
        agent,
        2_003,
        create_in("found on the way", TaskState::Draft),
    );
    first_device
        .receive(drafted.clone(), Trust::Untrusted)
        .unwrap();
    let draft = TaskId::from(drafted.id());
    authored.push(drafted);
    let mut second_device = fixture.state();
    for event in &authored[1..] {
        second_device.receive(event.clone(), Trust::Stored).unwrap();
    }
    assert_eq!(second_device.inbox(fixture.founder.key()).len(), 1);
    authored.push(fixture.apply(&mut first_device, 0, 3_000, draft_read(draft)));
    let once = first_device.inbox(fixture.founder.key());
    authored.push(fixture.apply(&mut second_device, 1, 3_000, draft_read(draft)));

    let reference = fold(causal_order(&authored));
    assert!(once.is_empty());
    assert_eq!(reference.inbox(fixture.founder.key()), once);
    for seed in 0..16 {
        assert_eq!(fold(shuffled(&authored, seed)), reference);
    }
}

#[test]
fn mentions_read_on_two_devices_leave_the_same_inbox_whatever_order_they_arrive_in() {
    use crate::inbox::Waiting;
    let fixture = Fixture::new(2);
    let mut first_device = fixture.state();
    let mut authored = vec![fixture.genesis.clone()];
    let created = fixture.apply(&mut first_device, 0, 2_000, create("work"));
    let task = TaskId::from(created.id());
    authored.push(created);
    let mut mentions = Vec::new();
    for index in 0..3 {
        let text = format!("@ada look at {index}");
        let written =
            fixture.apply_as_member(&mut first_device, 2_001 + index, comment(task, &text));
        mentions.push(crate::id::CommentId::from(written.id()));
        authored.push(written);
    }
    let mut second_device = fixture.state();
    for event in &authored[1..] {
        second_device.receive(event.clone(), Trust::Stored).unwrap();
    }
    // Concurrently, one device reads up to the second mention, the other up to the first, and
    // `@grace` marks all three read, which counts only for her.
    authored.push(fixture.apply(
        &mut second_device,
        1,
        3_000,
        mentions_read(task, mentions[1]),
    ));
    authored.push(fixture.apply(
        &mut first_device,
        0,
        3_000,
        mentions_read(task, mentions[0]),
    ));
    authored.push(fixture.apply_as_member(
        &mut first_device,
        3_000,
        mentions_read(task, mentions[2]),
    ));

    let waiting = |state: &State| -> Vec<_> {
        state
            .inbox(fixture.founder.key())
            .into_iter()
            .filter_map(|entry| match entry.waiting {
                Waiting::Mention { comment } => Some(comment),
                Waiting::Blocker { .. }
                | Waiting::PrincipalReview { .. }
                | Waiting::Recovery { .. }
                | Waiting::Draft => None,
            })
            .collect()
    };
    let reference = fold(causal_order(&authored));
    assert_eq!(waiting(&reference), vec![mentions[2]]);
    for seed in 0..16 {
        assert_eq!(fold(shuffled(&authored, seed)), reference);
    }
}
