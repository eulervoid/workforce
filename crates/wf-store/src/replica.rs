use std::collections::BTreeSet;
use std::sync::Arc;

use wf_core::event::{Commented, Event, EventBody, EventError, TaskMoved};
use wf_core::hlc::HLC_TOLERANCE_MS;
use wf_core::id::{EventId, WorkforceId};
use wf_core::identity::{Actor, DeviceSigner};
use wf_core::refs::PARSER_VERSION;
use wf_core::remedy::Remedy;
use wf_core::state::{BuildError, Disposition, EventIndex, FOLD_VERSION, Received, State, Trust};
use wf_core::sync::BatchReceived;
use wf_core::validate::{Invalid, PolicyViolation, ReplayError};

use crate::history::HistorySource;
use crate::store::{Commit, EventStore, PendingChange, SnapshotChange, StoreError, WF_VERSION};

/// A snapshot is written once this many events have been applied since the last one.
pub const SNAPSHOT_INTERVAL: usize = 256;

/// Bumped whenever the serialized shape of [`State`] or [`EventIndex`] changes. Snapshots are a
/// cache: a mismatch discards the snapshot and refolds from the log.
const SNAPSHOT_FORMAT: u32 = 45;

/// What a snapshot depends on besides the log. The version of wf covers what a release changed;
/// the others what changed between two builds of one version.
type SnapshotKey = (u32, u16, u32, String);

fn snapshot_key() -> SnapshotKey {
    (
        SNAPSHOT_FORMAT,
        PARSER_VERSION,
        FOLD_VERSION,
        WF_VERSION.to_owned(),
    )
}

#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
    #[error(transparent)]
    Invalid(#[from] Invalid),
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Debug, thiserror::Error)]
pub enum AuthorError {
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Policy(#[from] PolicyViolation),
    #[error("the signed statement names an hlc too far ahead of this device's clock")]
    SignedHlcInFuture,
    #[error("another event was written under this device's key")]
    OwnFeedEquivocated,
    #[error(transparent)]
    Sign(#[from] EventError),
    #[error(transparent)]
    Receive(#[from] ReceiveError),
}

#[derive(Debug, thiserror::Error)]
pub enum ForkError {
    #[error(transparent)]
    Receive(#[from] ReceiveError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("the history this fork was made from is not complete here")]
    HistoryIncomplete,
    #[error("writing what becomes of the tasks that were being worked on")]
    Author(#[from] AuthorError),
}

impl AuthorError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::Build(error) => error.remedy(),
            Self::Policy(violation) => violation.remedy(),
            Self::OwnFeedEquivocated => {
                Some(Remedy::new("join the workforce again as a new device"))
            }
            Self::SignedHlcInFuture | Self::Sign(_) | Self::Receive(_) => None,
        }
    }
}

/// A local replica: the durable log plus the state folded from it.
///
/// After a [`StoreError`] the in-memory state may be ahead of the log; drop the replica and
/// reopen it.
pub struct Replica<S: EventStore> {
    store: S,
    /// Shared with the readers that took it, so that taking it costs nothing; an event applied
    /// while a reader still holds it copies it once.
    state: Arc<State>,
    snapshot_event_count: usize,
    history: Option<Box<dyn HistorySource>>,
    /// The first write that failed, with its causes.
    failed_write: Option<String>,
}

impl<S: EventStore> Replica<S> {
    /// Loads the latest usable snapshot and replays the events written after it. The replica is
    /// for workforce `expected` and refuses the genesis of any other. A stored event that this
    /// version refuses does not keep the store from opening: [`State::refused_events`] lists it.
    pub fn open(store: S, expected: WorkforceId) -> Result<Self, StoreError> {
        let loaded = load_snapshot(&store)?;
        Self::fold(store, loaded, expected)
    }

    /// Ignores any snapshot and folds the whole log, then writes a fresh snapshot.
    pub fn refold(store: S, expected: WorkforceId) -> Result<Self, StoreError> {
        Self::fold(store, None, expected)
    }

    fn fold(store: S, snapshot: Option<State>, expected: WorkforceId) -> Result<Self, StoreError> {
        let snapshot = snapshot.filter(|state| state.workforce_id().is_some());
        let from_snapshot = snapshot.is_some();
        let mut state = snapshot.unwrap_or_else(|| State::expecting(expected));
        if let Some(found) = state.workforce_id().filter(|found| *found != expected) {
            return Err(StoreError::WrongWorkforce { expected, found });
        }
        let snapshot_event_count = state.event_count();

        let unseen = store.log_since(snapshot_event_count as u64)?;
        let replayed = unseen.len();
        for event in &unseen {
            state.replay(event).map_err(|error| match error {
                ReplayError::Refused {
                    invalid: Invalid::WrongWorkforce(found),
                    ..
                } => StoreError::WrongWorkforce { expected, found },
                ReplayError::Refused { .. } | ReplayError::MissingParent(_) => {
                    StoreError::Inconsistent(wf_core::error_chain(&error))
                }
            })?;
        }
        let refolded = refold_if_outdated(&store, &mut state, &[])?;

        let mut replica = Self {
            store,
            state: Arc::new(state),
            snapshot_event_count,
            history: None,
            failed_write: None,
        };
        // Admission may refuse what an earlier version parked unchecked; such an event is
        // dropped from the pending set rather than failing the open.
        let pending = replica.store.pending()?;
        replica.receive_events(pending, Trust::Stored)?;
        let needs_snapshot =
            refolded || replayed >= SNAPSHOT_INTERVAL || (!from_snapshot && replayed > 0);
        if needs_snapshot {
            replica.write_snapshot()?;
        }
        Ok(replica)
    }

    /// The write that failed after the state had taken the event in, so the state may be ahead
    /// of the log. Drop the replica and open it again.
    pub fn failed_write(&self) -> Option<&str> {
        self.failed_write.as_deref()
    }

    fn note_failed_write<T>(&mut self, result: &Result<T, StoreError>) {
        if let Err(error) = result {
            self.failed_write
                .get_or_insert_with(|| wf_core::error_chain(error));
        }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// The state as it is now, kept so while the replica changes. Taking it costs a reference
    /// count; the next event applied while it is held copies the state once.
    pub fn shared_state(&self) -> Arc<State> {
        Arc::clone(&self.state)
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    /// Validates an event and persists whatever it changed: itself, events it released from the
    /// pending set, or its own place in the pending set.
    pub fn receive(&mut self, event: Event) -> Result<Received, ReceiveError> {
        let received =
            Arc::make_mut(&mut self.state).receive_at(event.clone(), Trust::Untrusted, now_ms())?;
        self.persist(&event, &received)?;
        Ok(received)
    }

    /// Receives many events and persists the outcome once, which is much cheaper than one commit
    /// (and snapshot) per event when a peer sends a long log. Events that are invalid are counted
    /// and dropped.
    pub fn receive_batch(&mut self, events: Vec<Event>) -> Result<BatchReceived, StoreError> {
        self.receive_events(events, Trust::Untrusted)
    }

    fn receive_events(
        &mut self,
        events: Vec<Event>,
        trust: Trust,
    ) -> Result<BatchReceived, StoreError> {
        let result = self.receive_events_unchecked(events, trust);
        self.note_failed_write(&result);
        result
    }

    fn receive_events_unchecked(
        &mut self,
        events: Vec<Event>,
        trust: Trust,
    ) -> Result<BatchReceived, StoreError> {
        let mut applied: Vec<Event> = Vec::new();
        let mut parked: Vec<Event> = Vec::new();
        let mut released: Vec<EventId> = Vec::new();
        let mut rejected = 0;
        for event in events {
            let state = Arc::make_mut(&mut self.state);
            let result = match trust {
                Trust::Untrusted => state.receive_at(event.clone(), trust, now_ms()),
                Trust::Stored => state.receive(event.clone(), trust),
            };
            match result {
                Ok(received) => {
                    released.extend(received.applied.iter().map(Event::id));
                    released.extend(received.rejected.iter().map(|(id, _)| *id));
                    rejected += received.rejected.len();
                    if received.disposition == Disposition::Pending {
                        parked.push(event);
                    }
                    applied.extend(received.applied);
                }
                Err(_) => {
                    // Nothing to remove unless the event was pending already.
                    released.push(event.id());
                    rejected += 1;
                }
            }
        }
        let released: BTreeSet<EventId> = released.into_iter().collect();
        parked.retain(|event| !released.contains(&event.id()));
        let released: Vec<EventId> = released.into_iter().collect();
        let applied_count = applied.len();
        if applied.is_empty() && parked.is_empty() && released.is_empty() {
            return Ok(BatchReceived {
                applied: 0,
                rejected,
            });
        }
        self.commit_received(&applied, &parked, &released)?;
        Ok(BatchReceived {
            applied: applied_count,
            rejected,
        })
    }

    /// Where this replica looks for the history of the workforce it was forked from, before it
    /// asks a peer.
    pub fn set_history_source(&mut self, source: Box<dyn HistorySource>) {
        self.history = Some(source);
    }

    /// Takes in what `source` has of the history this fork is still waiting for. The events come
    /// from a store that checked them, so their signatures are not checked again.
    pub fn take_in_history(&mut self, source: &dyn HistorySource) -> Result<usize, StoreError> {
        let Some((parent, _)) = self.state.fork_point() else {
            return Ok(0);
        };
        let wanted = self.state.wanted_history();
        if wanted.is_empty() {
            return Ok(0);
        }
        let events = source.history_behind(parent, &wanted);
        Ok(self.receive_events(events, Trust::Stored)?.applied)
    }

    /// [`Replica::take_in_history`] from the source set with [`Replica::set_history_source`].
    pub fn fill_history(&mut self) -> Result<usize, StoreError> {
        let Some(source) = self.history.take() else {
            return Ok(0);
        };
        let result = self.take_in_history(source.as_ref());
        self.history = Some(source);
        result
    }

    /// Founds a fork in `store` from its genesis and the history `parent` holds. The fork is
    /// complete when this returns: nothing needs to be fetched from a peer, and the tasks `parent`
    /// was at work on are where the fork can go on with them ([`State::resettled_in`]), written by
    /// `signer`, the device of the genesis, before anyone else reads the fork.
    pub fn create_fork<P: EventStore + Send>(
        store: S,
        genesis: Event,
        parent: &Replica<P>,
        signer: &DeviceSigner,
        now_ms: u64,
    ) -> Result<Self, ForkError> {
        let daemon = Actor::Daemon(genesis.content.actor.principal());
        let mut replica = Self::open(store, WorkforceId::from(genesis.id()))?;
        replica.receive(genesis)?;
        replica.take_in_history(parent)?;
        if replica.state.history_incomplete() {
            return Err(ForkError::HistoryIncomplete);
        }
        for resettled in parent.state.resettled_in(&replica.state) {
            let why = replica.author(
                signer,
                daemon.clone(),
                now_ms,
                EventBody::Commented(Commented::plain(resettled.task.into(), resettled.why)),
            )?;
            replica.author(
                signer,
                daemon.clone(),
                now_ms,
                EventBody::TaskMoved(TaskMoved {
                    task: resettled.task,
                    to: resettled.to,
                    by_session: None,
                    because: Some(why.id().into()),
                }),
            )?;
        }
        Ok(replica)
    }

    /// Checks the policy rules, signs the next event of `signer` and persists it. Refuses when
    /// another event exists under the same key: this device was cloned or restored from a
    /// snapshot, and writing on would fork its feed further.
    pub fn author(
        &mut self,
        signer: &DeviceSigner,
        actor: Actor,
        now_ms: u64,
        body: EventBody,
    ) -> Result<Event, AuthorError> {
        let forked = self
            .state
            .feeds()
            .get(&signer.key())
            .is_some_and(|feed| feed.equivocated().is_some());
        if forked {
            return Err(AuthorError::OwnFeedEquivocated);
        }
        self.state.check_actor(signer.key(), &actor, &body)?;
        self.state.check_policy(&body)?;
        self.state.check_member_invite(&body, now_ms)?;
        let mut builder = self.state.builder(signer.key(), actor, now_ms)?;
        if let Some(invite) = body.redeemed_invite() {
            builder = builder.depending_on(invite);
        }
        // The signer chose the hlc of a policy or a rename before the event existed.
        if let Some(hlc) = body.signed_hlc() {
            if hlc.wall_ms() > now_ms.saturating_add(HLC_TOLERANCE_MS) {
                return Err(AuthorError::SignedHlcInFuture);
            }
            builder = builder.with_hlc(hlc);
        }
        let event = builder.sign(signer, body)?;
        // The builder's floor may lie beyond this device's clock (stored events, peers admitted
        // under an earlier clock), so the tolerance of `receive_at` must not judge own events.
        let received = Arc::make_mut(&mut self.state)
            .receive(event.clone(), Trust::Untrusted)
            .map_err(ReceiveError::from)?;
        self.persist(&event, &received)
            .map_err(ReceiveError::from)?;
        Ok(event)
    }

    fn persist(&mut self, submitted: &Event, received: &Received) -> Result<(), StoreError> {
        let result = self.persist_unchecked(submitted, received);
        self.note_failed_write(&result);
        result
    }

    fn persist_unchecked(
        &mut self,
        submitted: &Event,
        received: &Received,
    ) -> Result<(), StoreError> {
        let parked = received.disposition == Disposition::Pending;
        if received.applied.is_empty() && received.rejected.is_empty() && !parked {
            return Ok(());
        }
        let released: Vec<EventId> = received
            .applied
            .iter()
            .map(Event::id)
            .chain(received.rejected.iter().map(|(id, _)| *id))
            .collect();
        let parked_events = [submitted.clone()];
        let put: &[Event] = if parked { &parked_events } else { &[] };

        self.commit_received(&received.applied, put, &released)
    }

    /// Persists events the state took in: the applied ones are appended, `parked` joins the
    /// pending set and `released` leaves it, with a snapshot when one is due.
    fn commit_received(
        &mut self,
        applied: &[Event],
        parked: &[Event],
        released: &[EventId],
    ) -> Result<(), StoreError> {
        let refolded = self.state.is_outdated()
            && refold_if_outdated(&self.store, Arc::make_mut(&mut self.state), applied)?;
        // The snapshot before the refold would need it again at every open.
        let snapshot = (refolded || self.snapshot_due())
            .then(|| self.snapshot())
            .transpose()?;
        self.store.commit(Commit {
            append: applied,
            pending: PendingChange::Update {
                put: parked,
                remove: released,
            },
            snapshot: snapshot
                .as_deref()
                .map_or(SnapshotChange::Keep, SnapshotChange::Replace),
        })?;
        if snapshot.is_some() {
            self.snapshot_event_count = self.state.event_count();
        }
        Ok(())
    }

    /// A snapshot costs as much as the state is large, so the larger it is the longer the wait:
    /// writing one per few hundred events would make a long log quadratic to take in.
    fn snapshot_due(&self) -> bool {
        let interval = SNAPSHOT_INTERVAL.max(self.snapshot_event_count / 8);
        self.state.event_count() >= self.snapshot_event_count + interval
    }

    fn snapshot(&self) -> Result<Vec<u8>, StoreError> {
        Ok(wf_core::encoding::encode(&(
            snapshot_key(),
            &self.state,
            self.state.index(),
        ))?)
    }

    fn write_snapshot(&mut self) -> Result<(), StoreError> {
        let snapshot = self.snapshot()?;
        self.store.commit(Commit {
            snapshot: SnapshotChange::Replace(&snapshot),
            ..Commit::default()
        })?;
        self.snapshot_event_count = self.state.event_count();
        Ok(())
    }
}

/// Folds the state again from the log and then `applied`, which is not in the log yet, when a
/// removal made void what was folded before it. Returns whether it did.
fn refold_if_outdated<S: EventStore>(
    store: &S,
    state: &mut State,
    applied: &[Event],
) -> Result<bool, StoreError> {
    if !state.is_outdated() {
        return Ok(false);
    }
    let log = store.log_since(0)?;
    state.refold(log.iter().chain(applied));
    Ok(true)
}

/// `None` when there is no snapshot, or it is stale, unreadable or ahead of the log.
fn load_snapshot<S: EventStore>(store: &S) -> Result<Option<State>, StoreError> {
    let Some(stored) = store.snapshot()? else {
        return Ok(None);
    };
    let key = wf_core::encoding::decode_leading::<SnapshotKey>(&stored);
    if !key.is_ok_and(|key| key == snapshot_key()) {
        return Ok(None);
    }
    let Ok((_, state, index)) =
        wf_core::encoding::decode::<(SnapshotKey, State, EventIndex)>(&stored)
    else {
        return Ok(None);
    };
    let Some(state) = state.with_index(index) else {
        return Ok(None);
    };
    let position = state.event_count() as u64;
    if position > store.log_len()? {
        return Ok(None);
    }
    let consistent = match position.checked_sub(1) {
        None => true,
        Some(last) => store.log_id(last)?.is_some_and(|id| state.contains(&id)),
    };
    Ok(consistent.then_some(state))
}

/// Milliseconds of wall time since the Unix epoch.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use wf_core::id::EventId;
    use wf_core::testing::{golden_forking_state, golden_replaced_state, golden_state};

    use super::*;

    /// Postcard is not self-describing, so a snapshot of another shape can decode into a wrong
    /// `State` instead of failing. The pin below is of the encoded `golden_state()`,
    /// `golden_forking_state()` and `golden_replaced_state()`, each with its index.
    #[test]
    fn golden_snapshot_bytes() {
        let states = [
            golden_state(),
            golden_forking_state(),
            golden_replaced_state(),
        ];
        let encoded =
            wf_core::encoding::encode(&states.each_ref().map(|state| (state, state.index())))
                .unwrap();
        let hash = EventId::of(&encoded).to_string();
        assert_eq!(
            (SNAPSHOT_FORMAT, encoded.len(), hash.as_str()),
            GOLDEN_SNAPSHOT,
            "the encoded shape of `State` or `EventIndex` changed. Bump `SNAPSHOT_FORMAT` here \
             and, for `State`, `PROTOCOL_VERSION` in wf-daemon/src/proto.rs, then update \
             `GOLDEN_SNAPSHOT` here and `GOLDEN_REPLIES` there to what these tests print"
        );
    }

    const GOLDEN_SNAPSHOT: (u32, usize, &str) = (
        45,
        36_206,
        "gw4athw3ppnjhozixfqx255khxzic6xrm4fb4pnt2jx344t5yqaa",
    );
}
