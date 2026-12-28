//! Which events are void (SPEC §6, Void events): what a removed device wrote counts only as far as
//! it is in the causal past of its removal.
//!
//! Admission does not ask: a void event is admitted, stored and relayed as any other, and only the
//! fold leaves out what it says. Everything here follows from the causal past of the removals, so
//! it does not depend on the order events arrive in.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::crdt::Stamp;
use crate::event::{Event, EventBody};
use crate::hold::HoldScope;
use crate::id::{BundleId, EventId, SessionId, TaskId, WorkforceId};
use crate::identity::{AgentId, DeviceKey, PrincipalKey, Role};
use crate::session::Session;
use crate::state::{
    Binding, EventIndex, FeedHead, Invite, Joined, Known, Neighbours, Origin, State, VoidSubjects,
    Workforce,
};

/// A removal of a device that counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    pub device: DeviceKey,
    /// The principal who signed it.
    pub by: PrincipalKey,
    /// The device it was written on.
    pub written_by: DeviceKey,
    /// When it was written, and the event itself.
    pub stamp: Stamp,
}

/// The removals that count, and what is void because of them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Removals {
    pub(crate) counting: BTreeMap<EventId, Removal>,
    /// The void events by their author. A device without any has no entry.
    pub(crate) void: BTreeMap<DeviceKey, BTreeSet<EventId>>,
}

impl Removals {
    fn of(&self, device: DeviceKey) -> impl Iterator<Item = &Removal> {
        self.counting
            .values()
            .filter(move |removal| removal.device == device)
    }

    pub(crate) fn is_void(&self, author: &DeviceKey, id: &EventId) -> bool {
        self.void.get(author).is_some_and(|void| void.contains(id))
    }
}

/// A `DeviceBound` or `MemberJoined`: the first event of a device, which redeems an invite.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Join {
    pub(crate) invite: EventId,
    /// Whom it binds the device to.
    pub(crate) principal: PrincipalKey,
}

/// A removal, and what of the removed device is in its causal past. It is worked out once, when
/// the removal is applied: its whole causal past is here by then, and nothing joins it later.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AppliedRemoval {
    removal: Removal,
    /// How far the removal had seen the feed of the device: the one position it had reached, or
    /// one for each branch of a feed that equivocated. None when it had seen nothing.
    seen_up_to: BTreeSet<FeedHead>,
    /// The joins the removal had seen that redeem an invite of the device.
    seen_joins: BTreeSet<EventId>,
}

impl EventIndex {
    pub(crate) fn record(&mut self, event: &Event, id: EventId, origin: Origin) -> Neighbours {
        let content = &event.content;
        self.known.insert(
            id,
            Known {
                hlc: content.hlc,
                parents: event.causal_parents().collect(),
                author: content.author,
                seq: content.seq,
                origin,
            },
        );
        Neighbours {
            has_child: self.extended.contains(&id),
            has_sibling: content.prev.is_some_and(|prev| !self.extended.insert(prev)),
        }
    }

    /// Takes in what a recorded event says about who may write: a join, or a removal.
    pub(crate) fn take_in(&mut self, event: &Event, id: EventId) {
        let content = &event.content;
        if let Some(invite) = content.body.redeemed_invite() {
            let principal = content.actor.principal();
            self.joins
                .entry(content.author)
                .or_default()
                .insert(id, Join { invite, principal });
        }
        if let EventBody::DeviceRemoved(signed) = &content.body {
            let device = signed.statement.device;
            let past = self.causal_past(id);
            let mut seen_up_to: BTreeSet<FeedHead> = past
                .iter()
                .filter(|seen| self.known[seen].author == device)
                .map(|seen| self.position(*seen))
                .collect();
            for seen in seen_up_to.clone() {
                if let Some(prev) = self.prev(seen.id) {
                    seen_up_to.remove(&self.position(prev));
                }
            }
            let seen_joins = self
                .joins
                .values()
                .flatten()
                .filter(|(join, joined)| past.contains(join) && self.is_by(joined.invite, device))
                .map(|(join, _)| *join)
                .collect();
            let removal = Removal {
                device,
                by: signed.signer,
                written_by: content.author,
                stamp: Stamp {
                    hlc: content.hlc,
                    id,
                },
            };
            self.removals.insert(
                id,
                AppliedRemoval {
                    removal,
                    seen_up_to,
                    seen_joins,
                },
            );
        }
    }

    /// The events of this workforce that `id` comes after.
    fn causal_past(&self, id: EventId) -> BTreeSet<EventId> {
        let mut past = BTreeSet::new();
        let mut waiting = vec![id];
        while let Some(event) = waiting.pop() {
            for parent in &self.known[&event].parents {
                if self.is_own(parent) && past.insert(*parent) {
                    waiting.push(*parent);
                }
            }
        }
        past
    }

    fn is_own(&self, id: &EventId) -> bool {
        (self.known.get(id)).is_some_and(|known| known.origin == Origin::Own)
    }

    fn is_by(&self, id: EventId, device: DeviceKey) -> bool {
        (self.known.get(&id)).is_some_and(|known| known.author == device)
    }

    fn position(&self, id: EventId) -> FeedHead {
        FeedHead {
            seq: self.known[&id].seq,
            id,
        }
    }

    /// The event before `id` in its feed, unless that is of the workforce this one was forked
    /// from.
    fn prev(&self, id: EventId) -> Option<EventId> {
        let known = &self.known[&id];
        // A parent list starts with the `prev` of an event that has one.
        let prev = known.parents.first().filter(|_| known.seq > 1)?;
        self.is_own(prev).then_some(*prev)
    }

    /// `id` and the events before it in its feed, the latest first.
    fn feed_back_from(&self, id: EventId) -> impl Iterator<Item = EventId> + '_ {
        std::iter::successors(Some(id), |id| self.prev(*id))
    }

    /// Whether `applied` had seen the event `id` of the device it removes.
    fn had_seen(&self, applied: &AppliedRemoval, id: EventId) -> bool {
        let seq = self.known[&id].seq;
        applied.seen_up_to.iter().any(|seen| {
            self.feed_back_from(seen.id)
                .take_while(|before| self.known[before].seq >= seq)
                .any(|before| before == id)
        })
    }

    /// The join that the feed of `id` starts with. None for a device of the genesis.
    fn join_before(&self, id: EventId) -> Option<(EventId, Join)> {
        let joins = self.joins.get(&self.known[&id].author)?;
        let first = self.feed_back_from(id).last()?;
        Some((first, *joins.get(&first)?))
    }

    /// Whether `applied`, if it counts, takes away the right to write the event `id`: it had not
    /// seen the event, or not the join with an invite of the removed device that the author, or
    /// whoever invited them, came in by.
    fn cuts_off(&self, applied: &AppliedRemoval, id: EventId) -> bool {
        let removed = applied.removal.device;
        let mut id = id;
        loop {
            if self.is_by(id, removed) && !self.had_seen(applied, id) {
                return true;
            }
            let Some((join, joined)) = self.join_before(id) else {
                return false;
            };
            if self.is_by(joined.invite, removed) && !applied.seen_joins.contains(&join) {
                return true;
            }
            id = joined.invite;
        }
    }

    /// The removals that count. One that another cuts off is void as anything else its device
    /// wrote, and removes nobody. But removals that cut each other off, as of two devices of one
    /// principal that remove each other at the same time, all count: neither came first.
    fn counting_removals(&self) -> BTreeSet<EventId> {
        let cut_off_by: BTreeMap<EventId, BTreeSet<EventId>> = self
            .removals
            .keys()
            .map(|id| {
                let others = self.removals.iter().filter(|(other, _)| *other != id);
                let cutting = others.filter(|(_, applied)| self.cuts_off(applied, *id));
                (*id, cutting.map(|(other, _)| *other).collect())
            })
            .collect();
        let mut undecided: BTreeSet<EventId> = self.removals.keys().copied().collect();
        let mut counting = BTreeSet::new();
        while !undecided.is_empty() {
            // Those that cut off a removal, or one that does, as far as they are undecided.
            let depends_on: BTreeMap<EventId, BTreeSet<EventId>> = undecided
                .iter()
                .map(|id| {
                    let mut reached = BTreeSet::new();
                    let mut waiting = vec![*id];
                    while let Some(next) = waiting.pop() {
                        for cutting in cut_off_by[&next].intersection(&undecided) {
                            if reached.insert(*cutting) {
                                waiting.push(*cutting);
                            }
                        }
                    }
                    (*id, reached)
                })
                .collect();
            // Some always do: the relation without its circles has a first element.
            let only_cut_off_in_turn = depends_on
                .iter()
                .filter(|(id, others)| others.iter().all(|other| depends_on[other].contains(id)))
                .map(|(id, _)| *id);
            counting.extend(only_cut_off_in_turn);
            undecided.retain(|id| !counting.contains(id) && cut_off_by[id].is_disjoint(&counting));
        }
        counting
    }

    /// Judges every removal and every event from scratch.
    pub(crate) fn judge(&self) -> Removals {
        let counting = self.counting_removals();
        let applied: Vec<&AppliedRemoval> = counting.iter().map(|id| &self.removals[id]).collect();
        let void_joins: BTreeSet<EventId> = self
            .joins
            .values()
            .flat_map(BTreeMap::keys)
            .filter(|join| applied.iter().any(|applied| self.cuts_off(applied, **join)))
            .copied()
            .collect();
        let affected: BTreeSet<DeviceKey> = applied
            .iter()
            .map(|applied| applied.removal.device)
            .chain(void_joins.iter().map(|join| self.known[join].author))
            .collect();
        let mut feeds: BTreeMap<DeviceKey, BTreeSet<FeedHead>> = BTreeMap::new();
        if !affected.is_empty() {
            for (id, known) in &self.known {
                if known.origin == Origin::Own && affected.contains(&known.author) {
                    let feed = feeds.entry(known.author).or_default();
                    feed.insert(self.position(*id));
                }
            }
        }
        let mut void = BTreeMap::new();
        for (device, feed) in feeds {
            let seen: Vec<BTreeSet<EventId>> = applied
                .iter()
                .filter(|applied| applied.removal.device == device)
                .map(|applied| {
                    let positions = applied.seen_up_to.iter();
                    positions
                        .flat_map(|seen| self.feed_back_from(seen.id))
                        .collect()
                })
                .collect();
            let mut cut_off = BTreeSet::new();
            // In the order of `seq`, so that an event comes after the one before it in its feed.
            for FeedHead { id, .. } in feed {
                if void_joins.contains(&id)
                    || self.prev(id).is_some_and(|prev| cut_off.contains(&prev))
                    || seen.iter().any(|seen| !seen.contains(&id))
                {
                    cut_off.insert(id);
                }
            }
            cut_off.retain(|id| !counting.contains(id));
            if !cut_off.is_empty() {
                void.insert(device, cut_off);
            }
        }
        Removals {
            counting: applied
                .iter()
                .map(|applied| (applied.removal.stamp.id, applied.removal))
                .collect(),
            void,
        }
    }

    /// Whether an event that was just applied, and is no removal, is void under `removals`. No
    /// removal had seen it, or it would have been applied before.
    fn is_void_on_arrival(&self, removals: &Removals, event: &Event) -> bool {
        if removals.counting.is_empty() {
            return false;
        }
        let is_removed = |device: DeviceKey| removals.of(device).next().is_some();
        let is_cut_off = |id: EventId| {
            removals.is_void(&self.known[&id].author, &id)
                || removals.counting.contains_key(&id)
                    && (removals.counting.keys())
                        .any(|removal| self.cuts_off(&self.removals[removal], id))
        };
        let content = &event.content;
        is_removed(content.author)
            || match content.body.redeemed_invite() {
                Some(invite) => is_removed(self.known[&invite].author) || is_cut_off(invite),
                None => content
                    .prev
                    .is_some_and(|prev| self.is_own(&prev) && is_cut_off(prev)),
            }
    }
}

/// The void events of the history of a fork, whose events are in causal order. A removal only
/// says something about the workforce it was written in, so each is judged by itself.
pub(crate) fn void_in_history(history: &[(Stamp, Event)]) -> BTreeSet<EventId> {
    let workforce_of = |stamp: &Stamp, event: &Event| {
        (event.content.workforce).unwrap_or_else(|| WorkforceId::from(stamp.id))
    };
    let with_removals: BTreeSet<WorkforceId> = history
        .iter()
        .filter(|(_, event)| matches!(event.content.body, EventBody::DeviceRemoved(_)))
        .map(|(stamp, event)| workforce_of(stamp, event))
        .collect();
    let mut void = BTreeSet::new();
    for workforce in with_removals {
        let mut index = EventIndex::default();
        for (stamp, event) in history {
            if workforce_of(stamp, event) == workforce {
                index.record(event, stamp.id, Origin::Own);
                index.take_in(event, stamp.id);
            }
        }
        void.extend(index.judge().void.into_values().flatten());
    }
    void
}

impl State {
    /// Judges an event of this workforce that was just recorded: whether it is void. A removal can
    /// change what counts of the events folded before it, and the state is then outdated.
    pub(crate) fn judge_arrival(&mut self, event: &Event, id: EventId) -> bool {
        if !matches!(event.content.body, EventBody::DeviceRemoved(_)) {
            let void = self.index.is_void_on_arrival(&self.removals, event);
            if void {
                let of_author = self.removals.void.entry(event.content.author).or_default();
                of_author.insert(id);
            }
            return void;
        }
        let judged = self.index.judge();
        let author = event.content.author;
        let void = judged.is_void(&author, &id);
        let mut before = std::mem::replace(&mut self.removals, judged).void;
        if void {
            before.entry(author).or_default().insert(id);
        }
        self.outdated |= before != self.removals.void;
        void
    }

    /// The removals of devices that count, in the order they were written.
    pub fn removals(&self) -> Vec<&Removal> {
        let mut removals: Vec<&Removal> = self.removals.counting.values().collect();
        removals.sort_by_key(|removal| removal.stamp);
        removals
    }

    /// Who removed `device` and when, by the earliest of its removals. None while it is not
    /// removed.
    pub fn removal_of(&self, device: DeviceKey) -> Option<&Removal> {
        self.removals.of(device).min_by_key(|removal| removal.stamp)
    }

    /// The void events of each device that has any: those that a removed device wrote outside the
    /// causal past of its removal, and all of a device that joined with an invite of a removed one
    /// after its removal.
    pub fn void_events(&self) -> impl Iterator<Item = (DeviceKey, &BTreeSet<EventId>)> {
        self.removals
            .void
            .iter()
            .map(|(device, ids)| (*device, ids))
    }

    /// Whether what `event` says is part of this state. It is not when the event is void, when
    /// this version refuses it, or when it is about an item that only a void event created.
    pub fn counts(&self, event: &Event) -> bool {
        let nothing_left_out = self.refused.is_empty()
            && self.removals.void.is_empty()
            && self.void_in_history.is_empty();
        if nothing_left_out {
            return true;
        }
        let id = event.id();
        !self.refused.contains_key(&id)
            && !self.removals.is_void(&event.content.author, &id)
            && !self.void_in_history.contains(&id)
            && self
                .item_of(event)
                .is_none_or(|item| self.item(item).is_some())
    }

    /// Whether nobody new can join with `invite` as the device that made it was removed: the join
    /// would be void.
    pub fn is_withdrawn(&self, invite: &Invite) -> bool {
        self.removal_of(invite.made_on).is_some()
    }
}

/// What admission asks. It does not depend on what is void, so that every device admits the same
/// events whether or not it has heard of a removal: it finds what void events created as well.
impl Workforce {
    pub(crate) fn admits_task(&self, task: &TaskId) -> bool {
        self.tasks.contains_key(task) || self.void.tasks.contains(task)
    }

    pub(crate) fn admits_bundle(&self, bundle: &BundleId) -> bool {
        self.bundles.contains_key(bundle) || self.void.bundles.contains(bundle)
    }

    pub(crate) fn admits_agent(&self, agent: &AgentId) -> bool {
        self.agents.contains_key(agent) || self.void.agents.contains(agent)
    }

    pub(crate) fn admitted_session(&self, session: &SessionId) -> Option<&Session> {
        (self.sessions.get(session)).or_else(|| self.void.sessions.get(session))
    }

    pub(crate) fn admitted_invite(&self, invite: &EventId) -> Option<&Invite> {
        (self.invites.get(invite)).or_else(|| self.void.invites.get(invite))
    }

    pub(crate) fn admitted_hold(&self, hold: &EventId) -> Option<HoldScope> {
        (self.holds.get(hold).map(|hold| hold.scope)).or_else(|| self.void.holds.get(hold).copied())
    }

    /// The principal of a device, by the earliest of all its bindings.
    pub(crate) fn admitted_principal_of(&self, device: &DeviceKey) -> Option<PrincipalKey> {
        [self.devices.get(device), self.void.devices.get(device)]
            .into_iter()
            .flatten()
            .min_by_key(|binding| binding.stamp)
            .map(|binding| binding.principal)
    }

    pub(crate) fn admitted_role(&self, principal: &PrincipalKey) -> Option<Role> {
        let joined_void = || self.void.members.contains_key(principal);
        (self.members.get(principal).map(|member| member.role))
            .or_else(|| joined_void().then_some(Role::Member))
    }

    /// The joins of a member who was not seeded by the genesis, void ones too.
    pub(crate) fn admitted_joins(
        &self,
        principal: &PrincipalKey,
    ) -> impl Iterator<Item = EventId> + '_ {
        let counting = match self.members.get(principal).map(|member| &member.joined) {
            Some(Joined::Invite(joins)) => Some(joins),
            Some(Joined::Genesis) | None => None,
        };
        (counting.into_iter().flat_map(BTreeMap::keys))
            .map(|stamp| stamp.id)
            .chain(
                self.void
                    .members
                    .get(principal)
                    .into_iter()
                    .flatten()
                    .copied(),
            )
    }
}

impl VoidSubjects {
    /// Records that a void event bound `device`.
    pub(crate) fn bind(&mut self, device: DeviceKey, binding: Binding) {
        let earliest = self.devices.entry(device).or_insert(binding);
        if binding.stamp < earliest.stamp {
            *earliest = binding;
        }
    }
}
