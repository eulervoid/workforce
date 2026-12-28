//! Applying admitted events. Every register and set update here is commutative, so the result is
//! a function of the set of events, not of the order they were applied in.

use std::collections::{BTreeMap, BTreeSet};

use crate::crdt::{Lww, SetChange, Stamp};
use crate::event::{
    BundleChange, Change, Event, EventBody, EventContent, InviteCreated, InviteKind,
    SessionStarted, TaskLinked,
};
use crate::hold::Hold;
use crate::id::{BundleId, CommentId, EventId, HashId, ItemId, SessionId, TaskId};
use crate::identity::{Actor, AgentId, DeviceKey, PrincipalKey, Role, Signed};
use crate::item::{
    Bundle, Comment, Merge, MergeClaim, Resolved, Review, StateMove, Task, TaskState,
};
use crate::name::Handle;
use crate::refs;
use crate::removal::void_in_history;
use crate::session::{EndReason, Ended, Session, SessionRole, Verdict};
use crate::state::{
    AgentDefinition, Announcement, Binding, Feed, FeedHead, ForkState, Invite, Joined, Member,
    Origin, PolicyDoc, State, VoidSubjects, Workforce,
};
use crate::target::{Added, MoveCause, TargetMove};

impl State {
    /// Applies an event that [`State::receive`] has admitted.
    pub(crate) fn apply(&mut self, event: &Event, id: EventId, origin: Origin) {
        self.record_in_feed(event, id, origin);
        match origin {
            Origin::History => self.take_in_history(event, id),
            Origin::Own => {
                self.record_head(event, id);
                self.index.take_in(event, id);
                if self.judge_arrival(event, id) {
                    self.fold_void(event, id);
                } else {
                    self.fold_own(event, id);
                }
            }
        }
    }

    /// Whether a removal or an owner change made void, or no longer void, what was folded before it.
    /// The state still takes in events, but is not to be read until [`State::refold`].
    pub fn is_outdated(&self) -> bool {
        self.outdated
    }

    /// Folds the bodies of the applied events again, now that it is known which are void. `log`
    /// is all of them, in the order they were applied.
    pub fn refold<'a>(&mut self, log: impl IntoIterator<Item = &'a Event>) {
        let mut own: Vec<(EventId, &Event)> = Vec::new();
        let mut history = BTreeMap::new();
        for event in log {
            let id = event.id();
            match self.origin_of(&id) {
                Some(Origin::Own) => own.push((id, event)),
                Some(Origin::History) => {
                    history.insert(id, event.clone());
                }
                None => {}
            }
        }
        debug_assert_eq!(own.len() + history.len(), self.event_count, "the whole log");
        self.workforce = None;
        for (id, event) in own {
            if self.refused.contains_key(&id) {
                continue;
            }
            if self.judgement.is_void(&event.content.author, &id) {
                self.fold_void(event, id);
            } else {
                self.fold_own(event, id);
            }
            // Only a fork that has its whole history has events of its own after the genesis.
            if matches!(event.content.body, EventBody::Genesis(_))
                && let Some(ForkState::TakingIn {
                    wanted, admitted, ..
                }) = (self.workforce.as_mut()).and_then(|workforce| workforce.fork.as_mut())
            {
                wanted.clear();
                *admitted = std::mem::take(&mut history);
                self.fold_history();
            }
        }
        self.outdated = false;
    }

    /// Records a stored event that this version refuses, for `reason`, without folding its body:
    /// the feed goes on from it and what follows it finds its parent.
    pub(crate) fn record_refused(&mut self, event: &Event, id: EventId, reason: String) {
        self.record_in_feed(event, id, Origin::Own);
        self.record_head(event, id);
        self.refused.insert(id, reason);
    }

    fn record_in_feed(&mut self, event: &Event, id: EventId, origin: Origin) {
        let content = &event.content;
        self.event_count += 1;
        self.latest_hlc = self.latest_hlc.max(content.hlc);
        let around = self.index.record(event, id, origin);
        let head = FeedHead {
            seq: content.seq,
            id,
        };
        self.feeds
            .entry(content.author)
            .or_insert_with(Feed::new)
            .record(head, content.prev, around);
    }

    fn record_head(&mut self, event: &Event, id: EventId) {
        for parent in event.causal_parents() {
            self.heads.remove(&parent);
        }
        self.heads.insert(id);
    }

    fn fold_own(&mut self, event: &Event, id: EventId) {
        let content = &event.content;
        let stamp = Stamp {
            hlc: content.hlc,
            id,
        };
        if let EventBody::Genesis(signed) = &content.body {
            let genesis = &signed.statement;
            let mut members = BTreeMap::new();
            let mut devices = BTreeMap::new();
            let mut aliases = BTreeMap::new();
            let genesis_binding = |principal| Binding {
                principal,
                stamp,
                again: false,
                after: BTreeSet::new(),
            };
            let seeds = std::iter::once((&genesis.founder, Role::Founder))
                .chain(genesis.members.iter().map(|seed| (seed, Role::Member)));
            for (seed, role) in seeds {
                for previous in &seed.previous {
                    aliases.insert(*previous, seed.principal);
                }
                for device in &seed.devices {
                    devices.insert(*device, genesis_binding(seed.principal));
                }
                members.insert(
                    seed.principal,
                    Member {
                        handle: seed.handle.clone(),
                        role,
                        devices: seed.devices.iter().copied().collect(),
                        joined: Joined::Genesis,
                    },
                );
            }
            let policy = PolicyDoc::parse(&genesis.policy).unwrap_or_else(|_| PolicyDoc::default());
            self.expected = None;
            self.workforce = Some(Workforce {
                id: id.into(),
                name: Lww::new(genesis.name.clone(), stamp),
                founder: genesis.founder.principal,
                members,
                devices,
                policy_source: Lww::new(genesis.policy.clone(), stamp),
                policy: Lww::new(policy, stamp),
                agents: BTreeMap::new(),
                tasks: BTreeMap::new(),
                bundles: BTreeMap::new(),
                sessions: BTreeMap::new(),
                sessions_by_item: BTreeMap::new(),
                target_chains: BTreeMap::new(),
                invites: BTreeMap::new(),
                profiles: BTreeMap::new(),
                fork: genesis
                    .forked_from
                    .as_ref()
                    .map(|point| ForkState::starting_at(point.workforce, point.heads.clone())),
                aliases,
                handles_in_history: BTreeMap::new(),
                announcements: BTreeMap::new(),
                holds: BTreeMap::new(),
                lifted_holds: BTreeSet::new(),
                void: VoidSubjects::default(),
            });
            return;
        }

        self.fold_body(event, id, stamp, Origin::Own);
    }

    /// Takes in a void event: nothing it says is in the state, but admission still finds what it
    /// created, and a target is known to have been where it moved it.
    fn fold_void(&mut self, event: &Event, id: EventId) {
        let Some(workforce) = self.workforce.as_mut() else {
            return;
        };
        let content = &event.content;
        let stamp = Stamp {
            hlc: content.hlc,
            id,
        };
        let principal = content.actor.principal();
        match &content.body {
            EventBody::TaskCreated(_) => {
                workforce.void.tasks.insert(id.into());
            }
            EventBody::BundleCreated(_) => {
                workforce.void.bundles.insert(id.into());
            }
            EventBody::SessionStarted(started) => {
                let session = workforce.started_session(started, content, principal, stamp);
                workforce.void.sessions.insert(session.id, session);
            }
            EventBody::AgentDefined(crate::event::AgentDefined { name, .. })
            | EventBody::AgentRemoved(crate::event::AgentRemoved { name }) => {
                let agent = AgentId {
                    principal: workforce.key_here(&principal),
                    name: name.clone(),
                };
                workforce.void.agents.insert(agent);
            }
            EventBody::InviteCreated(signed) => {
                let invite = created_invite(signed, content.author);
                workforce.void.invites.insert(id, invite);
            }
            EventBody::DeviceBound(_) => {
                let binding = self.index.binding(content.author, stamp);
                workforce.void.bind(content.author, binding);
            }
            EventBody::MemberJoined(joined) => {
                workforce.void.invite_of_member.insert(id, joined.invite);
                let joins = workforce.void.members.entry(principal).or_default();
                joins.insert(id);
                let binding = self.index.binding(content.author, stamp);
                workforce.void.bind(content.author, binding);
            }
            EventBody::HoldPlaced(placed) => {
                workforce.void.holds.insert(id, placed.scope);
            }
            EventBody::Merged(merged) => {
                if let Some(onto) = merged.onto {
                    workforce.move_target_in_vain(TargetMove {
                        target: merged.target.clone(),
                        commit: merged.commit,
                        onto,
                        cause: MoveCause::Merge { task: merged.task },
                        device: content.author,
                        stamp,
                    });
                }
            }
            EventBody::TargetMoved(moved) => {
                workforce.move_target_in_vain(TargetMove {
                    target: moved.target.clone(),
                    commit: moved.commit,
                    onto: moved.onto,
                    cause: MoveCause::Push,
                    device: content.author,
                    stamp,
                });
            }
            // They create nothing that a later event can name, or only what admission looks for
            // in the causal past, as a comment.
            EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::TaskEdited(_)
            | EventBody::TaskMoved(_)
            | EventBody::TaskLinked(_)
            | EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::Commented(_)
            | EventBody::BundleEdited(_)
            | EventBody::BundleMoved(_)
            | EventBody::SessionEnded(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::Reviewed(_)
            | EventBody::MergeClaimed(_)
            | EventBody::CheckRun(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::HoldLifted(_)
            | EventBody::Unknown { .. } => {}
        }
    }

    /// Takes in an event of the history this workforce was forked from. It is only recorded here:
    /// history arrives newest first, so its bodies are folded once all of it has arrived.
    fn take_in_history(&mut self, event: &Event, id: EventId) {
        let known = &self.index.known;
        let Some(ForkState::TakingIn {
            wanted, admitted, ..
        }) = self
            .workforce
            .as_mut()
            .and_then(|workforce| workforce.fork.as_mut())
        else {
            return;
        };
        wanted.remove(&id);
        wanted.extend(
            event
                .causal_parents()
                .filter(|parent| !known.contains_key(parent)),
        );
        admitted.insert(id, event.clone());
        if wanted.is_empty() {
            self.fold_history();
        }
    }

    /// Folds the whole history of a fork, oldest event first, which puts every event after its
    /// parents.
    fn fold_history(&mut self) {
        let Some(workforce) = self.workforce.as_mut() else {
            return;
        };
        let Some(ForkState::TakingIn {
            parent,
            heads,
            admitted,
            ..
        }) = workforce.fork.take()
        else {
            return;
        };
        workforce.fork = Some(ForkState::Complete { parent, heads });
        let mut history: Vec<(Stamp, Event)> = admitted
            .into_iter()
            .map(|(id, event)| {
                let stamp = Stamp {
                    hlc: event.content.hlc,
                    id,
                };
                (stamp, event)
            })
            .collect();
        history.sort_by_key(|(stamp, _)| *stamp);
        self.void_in_history = void_in_history(&history);
        history.retain(|(stamp, _)| !self.void_in_history.contains(&stamp.id));
        workforce.handles_in_history = handles_given_in(&history);
        for (stamp, event) in history {
            self.fold_body(&event, stamp.id, stamp, Origin::History);
        }
    }

    fn fold_body(&mut self, event: &Event, id: EventId, stamp: Stamp, origin: Origin) {
        let content = &event.content;
        let principal = self.canonical(&content.actor.principal());
        let Some(workforce) = self.workforce.as_mut() else {
            return;
        };
        // An agent stays with the key that defined it, which admission goes by: whoever replaces
        // the key defines it again as they join.
        let agent_owner = workforce.key_here(&content.actor.principal());
        if origin == Origin::History
            && matches!(
                content.body,
                EventBody::Genesis(_)
                    | EventBody::PolicySet(_)
                    | EventBody::WorkforceRenamed(_)
                    | EventBody::InviteCreated(_)
                    | EventBody::DeviceBound(_)
                    | EventBody::MemberJoined(_)
                    | EventBody::ForkAnnounced(_)
                    | EventBody::SessionStarted(_)
                    | EventBody::SessionEnded(_)
                    | EventBody::SessionUsage(_)
                    | EventBody::SessionTime(_)
                    | EventBody::Reviewed(_)
                    | EventBody::Merged(_)
                    | EventBody::TargetMoved(_)
                    | EventBody::MergeClaimed(_)
                    | EventBody::CheckRun(_)
                    | EventBody::HoldPlaced(_)
                    | EventBody::HoldLifted(_)
                    | EventBody::DeviceRemoved(_)
                    | EventBody::OwnerAdded(_)
                    | EventBody::OwnerRemoved(_)
                    | EventBody::MemberRemoved(_)
                    | EventBody::Unknown { .. }
            )
        {
            return;
        }
        // What a device said about itself carries over for the devices the fork keeps.
        if origin == Origin::History
            && matches!(content.body, EventBody::DeviceProfile(_))
            && !workforce.devices.contains_key(&content.author)
        {
            return;
        }
        // Under the key that whoever wrote it has now.
        let actor = content.actor.with_principal(principal);
        match &content.body {
            EventBody::Genesis(_) | EventBody::Unknown { .. } => {}
            EventBody::ForkAnnounced(signed) => {
                workforce.announcements.insert(
                    id,
                    Announcement {
                        to: signed.statement.to,
                        members: signed.statement.members.clone(),
                        by: signed.signer,
                    },
                );
            }
            EventBody::InviteCreated(signed) => {
                workforce
                    .invites
                    .insert(id, created_invite(signed, content.author));
            }
            EventBody::DeviceRemoved(signed) => {
                // The device stays bound: what it wrote before is of its principal.
                for member in workforce.members.values_mut() {
                    member.devices.remove(&signed.statement.device);
                }
                let removed = signed.statement.device;
                workforce.end_sessions(stamp, |session| session.device == removed);
            }
            EventBody::MemberRemoved(signed) => {
                // The member stays known, for what they wrote ([`State::former_members`]).
                let removed = signed.statement.principal;
                if let Some(member) = workforce.members.get_mut(&removed) {
                    member.devices.clear();
                }
                workforce.end_sessions(stamp, |session| session.started_as == removed);
            }
            EventBody::OwnerAdded(crate::identity::Signed {
                statement: crate::event::OwnerAdded { principal, .. },
                ..
            })
            | EventBody::OwnerRemoved(crate::identity::Signed {
                statement: crate::event::OwnerRemoved { principal, .. },
                ..
            }) => {
                if let Some(member) = workforce.members.get_mut(principal) {
                    member.role = if self.judgement.owners.contains(principal) {
                        Role::Owner
                    } else {
                        Role::Member
                    };
                }
            }
            EventBody::DeviceBound(bound) => {
                let Some(invite) = workforce.invites.get_mut(&bound.invite) else {
                    return;
                };
                invite.redeemed_by.insert(content.author);
                workforce.bind(content.author, self.index.binding(content.author, stamp));
            }
            EventBody::MemberJoined(joined) => {
                let Some(invite) = workforce.invites.get_mut(&joined.invite) else {
                    return;
                };
                invite.redeemed_by.insert(content.author);
                let Some(handle) = workforce.handle_by(&joined.invite).cloned() else {
                    return;
                };
                let principal = joined.accepted.signer;
                let member = workforce
                    .members
                    .entry(principal)
                    .or_insert_with(|| Member {
                        handle,
                        role: Role::Member,
                        devices: BTreeSet::new(),
                        joined: Joined::Invite(BTreeMap::new()),
                    });
                // Admission refuses a member of the genesis.
                if let Joined::Invite(joins) = &mut member.joined {
                    joins.insert(stamp, joined.invite);
                }
                workforce.settle_handle(principal);
                workforce.bind(content.author, self.index.binding(content.author, stamp));
            }
            EventBody::DeviceProfile(profile) => {
                match workforce.profiles.get_mut(&content.author) {
                    Some(existing) => {
                        existing.set(profile.clone(), stamp);
                    }
                    None => {
                        workforce
                            .profiles
                            .insert(content.author, Lww::new(profile.clone(), stamp));
                    }
                }
            }
            EventBody::PolicySet(signed) => {
                workforce.set_policy(signed.statement.policy.clone(), stamp);
            }
            EventBody::WorkforceRenamed(signed) => {
                workforce.name.set(signed.statement.name.clone(), stamp);
            }
            EventBody::AgentDefined(_) | EventBody::AgentRemoved(_)
                if origin == Origin::History && !workforce.members.contains_key(&agent_owner) => {}
            EventBody::AgentDefined(defined) => {
                let agent = AgentId {
                    principal: agent_owner,
                    name: defined.name.clone(),
                };
                let definition = AgentDefinition {
                    harness: defined.harness.clone(),
                    model: defined.model.clone(),
                    capabilities: defined.capabilities.clone(),
                    roles: defined.roles.clone(),
                    autonomy: defined.autonomy.clone(),
                    instructions: defined.instructions.clone(),
                };
                match workforce.agents.get_mut(&agent) {
                    Some(existing) => {
                        existing.set(Some(definition), stamp);
                    }
                    None => {
                        workforce
                            .agents
                            .insert(agent, Lww::new(Some(definition), stamp));
                    }
                }
            }
            EventBody::AgentRemoved(removed) => {
                let agent = AgentId {
                    principal: agent_owner,
                    name: removed.name.clone(),
                };
                match workforce.agents.get_mut(&agent) {
                    Some(existing) => {
                        existing.set(None, stamp);
                    }
                    None => {
                        workforce.agents.insert(agent, Lww::new(None, stamp));
                    }
                }
            }
            EventBody::SessionStarted(started) => {
                let session = workforce.started_session(started, content, actor.principal(), stamp);
                workforce
                    .sessions_by_item
                    .entry(started.task)
                    .or_default()
                    .insert(session.id);
                workforce.sessions.insert(session.id, session);
                // One that started before a removal, and arrives after it, holds the task.
                if let Some(task) = workforce.tasks.get_mut(&started.task) {
                    task.settle_state(&workforce.sessions);
                }
            }
            EventBody::SessionEnded(ended) => {
                if let Some(session) = workforce.sessions.get_mut(&ended.session) {
                    session.end(Ended {
                        reason: ended.reason,
                        because: ended.because,
                        stamp,
                    });
                }
                if let (Some(head), Some(session)) =
                    (ended.head, workforce.sessions.get_mut(&ended.session))
                {
                    session.name_head(head, stamp);
                }
                // A takeover that arrives after what the session wrote undoes its moves.
                if let Some(session) = workforce.sessions.get(&ended.session)
                    && let Some(task) = workforce.tasks.get_mut(&session.task)
                {
                    task.settle_state(&workforce.sessions);
                }
            }
            EventBody::SessionUsage(counted) => {
                if let Some(session) = workforce.sessions.get_mut(&counted.session) {
                    session.count_usage(counted.usage.clone(), stamp);
                }
            }
            EventBody::SessionTime(counted) => {
                if let Some(session) = workforce.sessions.get_mut(&counted.session) {
                    session.count_tool_time(counted.tool_time.clone(), stamp);
                }
            }
            EventBody::Reviewed(review) => {
                if let Some(item) = workforce.tasks.get_mut(&review.task) {
                    item.item.touch(stamp, &actor);
                    // Requesting changes sends the work back: the item is open for the next
                    // session, in the same event. Whether the type still uses `open` is not
                    // asked: a concurrent policy change must not decide the outcome. A request
                    // that reached the round limit says so itself, and the item stays in review
                    // for the principal.
                    if review.verdict == Verdict::RequestChanges
                        && review.round_limit_reached.is_none()
                    {
                        let by_session = match &actor {
                            Actor::Agent { session, .. } => Some(*session),
                            Actor::Principal(_) | Actor::Daemon(_) => None,
                        };
                        item.record_move(
                            StateMove::Moved {
                                to: TaskState::Open,
                                by_session,
                            },
                            stamp,
                            &workforce.sessions,
                        );
                    }
                    item.verdicts.insert(
                        id,
                        Review {
                            commit: review.commit,
                            verdict: review.verdict,
                            by: actor.clone(),
                            round_limit_reached: review.round_limit_reached,
                            stamp,
                        },
                    );
                }
            }
            EventBody::Merged(merged) => {
                if let Some(item) = workforce.tasks.get_mut(&merged.task) {
                    item.item.touch(stamp, &actor);
                    item.merges.insert(
                        id,
                        Merge {
                            reviewed: merged.reviewed,
                            commit: merged.commit,
                            onto: merged.onto,
                            target: merged.target.clone(),
                            lost: false,
                            stamp,
                        },
                    );
                }
                if let Some(onto) = merged.onto {
                    workforce.move_target(TargetMove {
                        target: merged.target.clone(),
                        commit: merged.commit,
                        onto,
                        cause: MoveCause::Merge { task: merged.task },
                        device: content.author,
                        stamp,
                    });
                }
            }
            EventBody::TargetMoved(moved) => {
                workforce.move_target(TargetMove {
                    target: moved.target.clone(),
                    commit: moved.commit,
                    onto: moved.onto,
                    cause: MoveCause::Push,
                    device: content.author,
                    stamp,
                });
            }
            EventBody::CheckRun(run) => {
                if let Some(item) = workforce.tasks.get_mut(&run.task) {
                    item.check_runs.insert(id, run.clone());
                }
            }
            EventBody::MergeClaimed(claimed) => {
                if let Some(item) = workforce.tasks.get_mut(&claimed.task) {
                    item.merge_claims.insert(
                        id,
                        MergeClaim {
                            commit: claimed.commit,
                            device: content.author,
                            stamp,
                        },
                    );
                }
            }
            EventBody::TaskCreated(created) => {
                let task = TaskId::from(id);
                let mut created = created.clone();
                created.bundle = created.bundle.filter(|id| workforce.has_bundle(id));
                created.depends_on.retain(|id| workforce.has_task(id));
                workforce
                    .tasks
                    .insert(task, Task::new(task, actor.clone(), stamp, &created));
            }
            EventBody::TaskEdited(edited) => {
                let bundles = &workforce.bundles;
                if let Some(item) = workforce.tasks.get_mut(&edited.task) {
                    item.item.touch(stamp, &actor);
                    for change in &edited.changes {
                        apply_change(item, change, stamp, &actor, bundles);
                    }
                }
            }
            EventBody::TaskMoved(moved) => {
                if let Some(item) = workforce.tasks.get_mut(&moved.task) {
                    item.item.touch(stamp, &actor);
                    item.record_move(
                        StateMove::Moved {
                            to: moved.to,
                            by_session: moved.by_session,
                        },
                        stamp,
                        &workforce.sessions,
                    );
                }
            }
            EventBody::TaskLinked(TaskLinked {
                task: item,
                depends_on,
            }) => {
                let (SetChange::Add(target) | SetChange::Remove { value: target, .. }) = depends_on;
                // Nothing waits for a void task.
                if !workforce.has_task(target) {
                    return;
                }
                if let Some(item) = workforce.tasks.get_mut(item) {
                    item.item.touch(stamp, &actor);
                    item.depends_on.apply(depends_on, stamp);
                }
            }
            EventBody::ItemArchived(reference) => {
                if let Some(item) = workforce.item_mut(reference.item) {
                    item.touch(stamp, &actor);
                    item.archived.set(Some(content.hlc), stamp);
                }
            }
            EventBody::ItemUnarchived(reference) => {
                if let Some(item) = workforce.item_mut(reference.item) {
                    item.touch(stamp, &actor);
                    item.archived.set(None, stamp);
                }
            }
            EventBody::BundleCreated(created) => {
                let bundle = BundleId::from(id);
                workforce
                    .bundles
                    .insert(bundle, Bundle::new(bundle, actor.clone(), stamp, created));
            }
            EventBody::BundleEdited(edited) => {
                if let Some(bundle) = workforce.bundles.get_mut(&edited.bundle) {
                    bundle.item.touch(stamp, &actor);
                    for change in &edited.changes {
                        apply_bundle_change(bundle, change, stamp, &actor);
                    }
                }
            }
            EventBody::BundleMoved(moved) => {
                if let Some(bundle) = workforce.bundles.get_mut(&moved.bundle) {
                    bundle.item.touch(stamp, &actor);
                    bundle.state.set(moved.to, stamp);
                }
            }
            EventBody::HoldPlaced(placed) => {
                workforce.holds.insert(
                    id,
                    Hold {
                        id,
                        scope: placed.scope,
                        note: placed.note.clone(),
                        by: actor.principal(),
                        placed: content.hlc,
                    },
                );
            }
            EventBody::HoldLifted(lifted) => {
                workforce.lifted_holds.insert(lifted.hold);
            }
            EventBody::MentionsRead(read) => {
                // Only a principal is mentioned in the inbox; what an agent or a daemon writes
                // here counts for nothing.
                if let Actor::Principal(principal) = actor
                    && let Some(item) = workforce.item_mut(read.item)
                    && let Some(comment) = item.comments.get(&read.up_to)
                {
                    let at = comment.at;
                    item.mark_mentions_read(principal, at, read.up_to);
                }
            }
            EventBody::DraftRead(read) => {
                // Admission refuses one that no principal wrote.
                if let Actor::Principal(principal) = actor
                    && let Some(item) = workforce.item_mut(read.item)
                {
                    item.draft_read.insert(principal);
                }
            }
            EventBody::Commented(comment) => {
                if let (Some(head), Actor::Agent { session, .. }) = (comment.head, &actor)
                    && let Some(session) = workforce.sessions.get_mut(session)
                {
                    session.name_head(head, stamp);
                }
                if let Some(item) = workforce.item_mut(comment.item) {
                    item.touch(stamp, &actor);
                    let by = CommentId::from(id);
                    item.comments.insert(
                        by,
                        Comment {
                            kind: comment.kind,
                            by: actor.clone(),
                            at: content.hlc,
                            step: comment.step,
                            tokens: refs::parse(&comment.text),
                            resolved: None,
                        },
                    );
                    for resolved in &comment.resolves {
                        let Some(target) = item.comments.get_mut(resolved) else {
                            continue;
                        };
                        if !target.kind.is_resolvable() {
                            continue;
                        }
                        if target.resolved.is_none_or(|earlier| stamp < earlier.stamp) {
                            target.resolved = Some(Resolved { by, stamp });
                        }
                    }
                }
            }
        }
    }
}

impl Workforce {
    fn has_task(&self, id: &TaskId) -> bool {
        self.tasks.contains_key(id)
    }

    fn has_bundle(&self, id: &BundleId) -> bool {
        self.bundles.contains_key(id)
    }

    /// The item with this id, whatever its kind.
    fn item_mut(&mut self, id: ItemId) -> Option<&mut crate::item::Item> {
        let task = TaskId::from_bytes(*id.as_bytes());
        let bundle = BundleId::from_bytes(*id.as_bytes());
        match self.tasks.get_mut(&task) {
            Some(task) => Some(&mut task.item),
            None => self.bundles.get_mut(&bundle).map(|bundle| &mut bundle.item),
        }
    }

    fn started_session(
        &self,
        started: &SessionStarted,
        content: &EventContent,
        principal: PrincipalKey,
        stamp: Stamp,
    ) -> Session {
        Session {
            id: SessionId::from(stamp.id),
            agent: AgentId {
                principal,
                name: started.agent.clone(),
            },
            started_as: content.actor.principal(),
            task: started.task,
            role: started.role.clone(),
            device: content.author,
            started: stamp,
            ended: None,
            head: None,
            usage: None,
            tool_time: None,
        }
    }

    /// Gives `principal` the handle of their first join, and those who replaced their key too: a
    /// join can arrive that is earlier than those before it.
    fn settle_handle(&mut self, principal: PrincipalKey) {
        let first_invite = |member: &Member| match &member.joined {
            Joined::Invite(joins) => joins.first_key_value().map(|(_, invite)| *invite),
            Joined::Genesis => None,
        };
        let handle = (self.members.get(&principal))
            .and_then(first_invite)
            .and_then(|invite| self.handle_by(&invite).cloned());
        let (Some(handle), Some(member)) = (handle, self.members.get_mut(&principal)) else {
            return;
        };
        if member.handle == handle {
            return;
        }
        member.handle = handle;
        let replacing: Vec<PrincipalKey> = (self.members.iter())
            .filter(|(_, member)| {
                (first_invite(member))
                    .and_then(|invite| self.invites.get(&invite))
                    .is_some_and(|invite| invite.kind == InviteKind::Replacement { principal })
            })
            .map(|(replacing, _)| *replacing)
            .collect();
        for replacing in replacing {
            self.settle_handle(replacing);
        }
    }

    /// Binds `device` to the principal of `binding`, unless the binding it has wins over this one.
    fn bind(&mut self, device: DeviceKey, binding: Binding) {
        if (self.devices.get(&device)).is_some_and(|existing| !binding.wins_over(existing)) {
            return;
        }
        let principal = binding.principal;
        if let Some(previous) = self.devices.insert(device, binding)
            && let Some(member) = self.members.get_mut(&previous.principal)
        {
            member.devices.remove(&device);
        }
        if let Some(member) = self.members.get_mut(&principal) {
            member.devices.insert(device);
        }
    }

    /// Ends the sessions that `was_removed` names, those of the device or the member that the
    /// removal at `stamp` removed, and opens what they worked on. Every one of them that counts is
    /// folded by now: the removal had seen it.
    fn end_sessions(&mut self, stamp: Stamp, was_removed: impl Fn(&Session) -> bool) {
        let mut worked_on = BTreeSet::new();
        for session in self.sessions.values_mut() {
            if !was_removed(session) {
                continue;
            }
            session.end(Ended {
                reason: EndReason::DeviceRemoved,
                because: None,
                stamp,
            });
            if session.role == SessionRole::Work {
                worked_on.insert(session.task);
            }
        }
        for task in worked_on {
            if let Some(task) = self.tasks.get_mut(&task) {
                task.record_move(StateMove::WorkerRemoved, stamp, &self.sessions);
            }
        }
    }

    /// Records a void move of a target next to the chain of its branch.
    fn move_target_in_vain(&mut self, step: TargetMove) {
        let chain = self.target_chains.entry(step.target.clone()).or_default();
        chain.add_void(step);
    }

    /// Records a move of a target in the chain of its branch, and marks the merges that lost a
    /// fork of it.
    fn move_target(&mut self, step: TargetMove) {
        let chain = self.target_chains.entry(step.target.clone()).or_default();
        match chain.add(step) {
            Added::AtTheEnd => {}
            Added::MadeAgain => {
                let lost = chain.lost();
                for step in chain.moves() {
                    if let MoveCause::Merge { task: item } = step.cause
                        && let Some(merge) = self
                            .tasks
                            .get_mut(&item)
                            .and_then(|task| task.merges.get_mut(&step.event()))
                    {
                        merge.lost = lost.contains(&step.event());
                    }
                }
            }
        }
    }
}

/// The handle each principal had in `history`, which is in the order of its stamps: from the genesis
/// that seeded them, or from the invite of their first join.
fn handles_given_in(history: &[(Stamp, Event)]) -> BTreeMap<PrincipalKey, Handle> {
    let mut invited: BTreeMap<EventId, Handle> = BTreeMap::new();
    let mut handles: BTreeMap<PrincipalKey, Handle> = BTreeMap::new();
    for (stamp, event) in history {
        if let EventBody::Genesis(signed) = &event.content.body {
            let genesis = &signed.statement;
            for seed in std::iter::once(&genesis.founder).chain(&genesis.members) {
                for principal in seed.previous.iter().chain([&seed.principal]) {
                    handles.insert(*principal, seed.handle.clone());
                }
            }
        } else if let EventBody::InviteCreated(signed) = &event.content.body
            && let Some(handle) = match &signed.statement.kind {
                InviteKind::Device => None,
                InviteKind::Member { handle } => Some(handle),
                InviteKind::Replacement { principal } => handles.get(principal),
            }
        {
            invited.insert(stamp.id, handle.clone());
        } else if let EventBody::MemberJoined(joined) = &event.content.body
            && let Some(handle) = invited.get(&joined.invite)
        {
            handles
                .entry(joined.accepted.signer)
                .or_insert_with(|| handle.clone());
        }
    }
    handles
}

fn created_invite(signed: &Signed<InviteCreated>, made_on: DeviceKey) -> Invite {
    let created = &signed.statement;
    Invite {
        kind: created.kind.clone(),
        principal: signed.signer,
        key: created.invite,
        expires_ms: created.expires_ms,
        made_on,
        redeemed_by: BTreeSet::new(),
    }
}

/// `bundles` are those there are: a task put into a void one is in none.
fn apply_change(
    item: &mut Task,
    change: &Change,
    stamp: Stamp,
    actor: &Actor,
    bundles: &BTreeMap<BundleId, Bundle>,
) {
    match change {
        Change::Title(title) => {
            item.item.title.set(title.clone(), stamp);
        }
        Change::Body(body) => {
            let written = crate::item::WrittenBody {
                body: crate::item::body_of(body),
                by: actor.clone(),
            };
            if item.item.body.set(written, stamp) {
                item.step_marks.retain(|_, mark| mark.stamp() > stamp);
            }
        }
        // Marks older than the body are dropped, so the stored marks do not depend on arrival order.
        Change::StepDone { step, done } if stamp > item.item.body.stamp() => {
            match item.step_marks.get_mut(step) {
                Some(mark) => {
                    mark.set(*done, stamp);
                }
                None => {
                    item.step_marks.insert(*step, Lww::new(*done, stamp));
                }
            }
        }
        Change::StepDone { .. } => {}
        Change::Priority(priority) => {
            item.priority.set(*priority, stamp);
        }
        Change::ReviewLevel(review) => {
            item.review.set(review.clone(), stamp);
        }
        Change::RecoveryLevel(recovery) => {
            item.recovery.set(recovery.clone(), stamp);
        }
        Change::Labels(change) => item.labels.apply(change, stamp),
        Change::Requires(change) => item.requires.apply(change, stamp),
        Change::Bundle(bundle) => {
            let bundle = bundle.filter(|id| bundles.contains_key(id));
            item.bundle.set(bundle, stamp);
        }
        Change::Target(target) => {
            item.target.set(target.clone(), stamp);
        }
    }
}

fn apply_bundle_change(bundle: &mut Bundle, change: &BundleChange, stamp: Stamp, actor: &Actor) {
    match change {
        BundleChange::Title(title) => {
            bundle.item.title.set(title.clone(), stamp);
        }
        BundleChange::Body(body) => {
            let written = crate::item::WrittenBody {
                body: crate::item::body_of(body),
                by: actor.clone(),
            };
            bundle.item.body.set(written, stamp);
        }
        BundleChange::Priority(priority) => {
            bundle.priority.set(*priority, stamp);
        }
        BundleChange::Target(target) => {
            bundle.target.set(target.clone(), stamp);
        }
    }
}
