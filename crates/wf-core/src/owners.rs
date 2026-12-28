//! Who is an owner, and what written as one counts (SPEC §5, Owners).
//!
//! The founder makes members owners and takes the role back. Admission lets in what was written as
//! an owner by whoever had been made one in its causal past, whether or not that still stands: it
//! cannot tell, as the addition or a removal may be void themselves. What counts is judged here,
//! from causal pasts alone, so that the order events arrive in does not matter.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::event::{Event, EventBody};
use crate::id::EventId;
use crate::identity::PrincipalKey;
use crate::removal::{Removed, SignedRemoval};
use crate::state::EventIndex;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RoleChange {
    Added,
    Removed,
}

/// An `OwnerAdded` or `OwnerRemoved`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OwnerChange {
    principal: PrincipalKey,
    change: RoleChange,
    /// The owner changes and the owner acts in its causal past.
    had_seen: BTreeSet<EventId>,
}

/// An event that its principal, who is not the founder, could only write as an owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OwnerAct {
    by: PrincipalKey,
    /// The member it removes, or whose device it removes: several only for a device whose key was
    /// bound twice. Empty when it removes nothing.
    removes_from: BTreeSet<PrincipalKey>,
    /// The owner changes in its causal past.
    had_seen: BTreeSet<EventId>,
}

/// Every owner change and owner act of the log, also those that do not count. What each had seen
/// is worked out once, when it is applied: its whole causal past is here by then.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OwnerIndex {
    pub(crate) founder: Option<PrincipalKey>,
    changes: BTreeMap<EventId, OwnerChange>,
    acts: BTreeMap<EventId, OwnerAct>,
}

impl EventIndex {
    /// Takes in what a recorded event says about owners, or does as one.
    pub(crate) fn take_in_owners(&mut self, event: &Event, id: EventId) {
        let body = &event.content.body;
        let (principal, change) = if let EventBody::OwnerAdded(signed) = body {
            (signed.statement.principal, RoleChange::Added)
        } else if let EventBody::OwnerRemoved(signed) = body {
            (signed.statement.principal, RoleChange::Removed)
        } else {
            return self.take_in_owner_act(body, id);
        };
        let past = self.causal_past(id);
        let (changes, acts) = (self.owners.changes.keys(), self.owners.acts.keys());
        let had_seen = (changes.chain(acts))
            .filter(|seen| past.contains(seen))
            .copied()
            .collect();
        let change = OwnerChange {
            principal,
            change,
            had_seen,
        };
        self.owners.changes.insert(id, change);
    }

    fn take_in_owner_act(&mut self, body: &EventBody, id: EventId) {
        let removal = SignedRemoval::of(body);
        let signer = (body.signed_as_owner().map(|statement| statement.signer))
            .or(removal.as_ref().map(SignedRemoval::by));
        let Some(by) = signer else {
            return;
        };
        if self.owners.founder == Some(by) {
            return;
        }
        let past = self.causal_past(id);
        let removes_from = match removal.map(|removal| removal.removes()) {
            Some(Removed::Device(device)) => {
                self.principals_of(device, |join| past.contains(&join))
            }
            Some(Removed::Member(principal)) => [principal].into(),
            None => BTreeSet::new(),
        };
        // Their own device a member removes as a member.
        if removes_from.contains(&by) {
            return;
        }
        let act = OwnerAct {
            by,
            removes_from,
            had_seen: (self.owners.changes.keys())
                .filter(|seen| past.contains(seen))
                .copied()
                .collect(),
        };
        self.owners.acts.insert(id, act);
    }
}

impl OwnerIndex {
    pub(crate) fn changes(&self) -> impl Iterator<Item = &EventId> {
        self.changes.keys()
    }

    pub(crate) fn acts(&self) -> impl Iterator<Item = &EventId> {
        self.acts.keys()
    }

    /// The events that made `principal` an owner, void ones too.
    pub(crate) fn additions_of(&self, principal: PrincipalKey) -> impl Iterator<Item = EventId> {
        self.of(principal, RoleChange::Added).map(|(id, _)| id)
    }

    fn of(
        &self,
        principal: PrincipalKey,
        wanted: RoleChange,
    ) -> impl Iterator<Item = (EventId, &OwnerChange)> {
        (self.changes.iter())
            .filter(move |(_, change)| change.principal == principal && change.change == wanted)
            .map(|(id, change)| (*id, change))
    }

    /// Whether one of the additions of `principal` that are `known` stands against every removal
    /// that `applies`: it stands against those it had seen, as the role was given again after
    /// them. Of an addition and a removal made at the same time the removal wins. Only the changes
    /// in `counting` are asked.
    fn holds_role(
        &self,
        counting: &BTreeSet<EventId>,
        principal: PrincipalKey,
        known: impl Fn(EventId) -> bool,
        applies: impl Fn(EventId, &OwnerChange) -> bool,
    ) -> bool {
        let removals: Vec<EventId> = self
            .of(principal, RoleChange::Removed)
            .filter(|(id, removal)| counting.contains(id) && applies(*id, removal))
            .map(|(id, _)| id)
            .collect();
        self.of(principal, RoleChange::Added)
            .filter(|(id, _)| counting.contains(id) && known(*id))
            .any(|(_, addition)| removals.iter().all(|id| addition.had_seen.contains(id)))
    }

    /// Who is an owner, by the changes in `counting`.
    pub(crate) fn owners(&self, counting: &BTreeSet<EventId>) -> BTreeSet<PrincipalKey> {
        (self.changes.values().map(|change| change.principal))
            .filter(|principal| self.holds_role(counting, *principal, |_| true, |_, _| true))
            .collect()
    }

    /// Whether `id` is an act that needed the role of an owner and was written without it: before
    /// it was given, or after it was taken back by a removal that had not seen the act. So is the
    /// removal of who was an owner as far as the act had seen, or of a device of theirs.
    pub(crate) fn is_out_of_role(&self, counting: &BTreeSet<EventId>, id: EventId) -> bool {
        let Some(act) = self.acts.get(&id) else {
            return false;
        };
        let had_seen = |change: EventId| act.had_seen.contains(&change);
        let wrote_as_owner = self.holds_role(counting, act.by, had_seen, |_, removal| {
            !removal.had_seen.contains(&id)
        });
        let of_an_owner = act.removes_from.iter().any(|principal| {
            self.holds_role(counting, *principal, had_seen, |removal, _| {
                had_seen(removal)
            })
        });
        !wrote_as_owner || of_an_owner
    }
}
