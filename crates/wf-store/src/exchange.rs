//! What peers ask of a replica when they sync with it: the questions of the sync protocol,
//! answered from the log and the folded state.

use std::collections::BTreeSet;

use wf_core::event::Event;
use wf_core::id::EventId;
use wf_core::state::Origin;
use wf_core::sync::{self, Versions};

use crate::history::history_behind;
use crate::replica::Replica;
use crate::store::{EventStore, StoreError};

/// How many events of a fork's history one request for it may bring along.
const MAX_HISTORY_PER_REQUEST: usize = 4096;

impl<S: EventStore> Replica<S> {
    pub fn versions(&self) -> Versions {
        self.state().versions()
    }

    /// The ids of everything the peer lacks given its versions, in an order every event follows its
    /// parents. The history a fork was made from is not part of it: the peer asks for that by id.
    ///
    /// Only ids, so that the log is never in memory as a whole and the replica is free for other
    /// work while the events go out: [`Replica::events_by_id`] reads some of them at a time.
    pub fn ids_after(&self, theirs: &Versions) -> Result<Vec<EventId>, StoreError> {
        let mut ids = Vec::new();
        for outgoing in sync::ahead_of(&self.state().versions(), theirs) {
            ids.extend(
                self.store()
                    .feed_since(&outgoing.author, outgoing.after_seq)?,
            );
            ids.extend(outgoing.tips);
        }
        ids.retain(|id| self.state().origin_of(id) == Some(Origin::Own));
        Ok(self.state().causal_order(ids))
    }

    /// The events asked for that this replica has. Events of the workforce come parents first. A
    /// request for history of the fork it was made from brings the history behind it along,
    /// newest first, because the receiver takes in an event only once something it already has
    /// names it.
    pub fn events_by_id(&self, ids: &[EventId]) -> Result<Vec<Event>, StoreError> {
        let mut own = Vec::new();
        let mut asked_history = BTreeSet::new();
        for id in ids {
            match self.state().origin_of(id) {
                Some(Origin::Own) => own.push(*id),
                Some(Origin::History) => {
                    asked_history.insert(*id);
                }
                None => {}
            }
        }
        let mut events = Vec::new();
        for id in self.state().causal_order(own) {
            events.extend(self.store().event(&id)?);
        }
        events.extend(history_behind(
            self.store(),
            &asked_history,
            MAX_HISTORY_PER_REQUEST,
        )?);
        Ok(events)
    }

    /// Parents of parked events that are not known yet.
    pub fn missing_parents(&self) -> Vec<EventId> {
        self.state().missing_parents().into_iter().collect()
    }
}
