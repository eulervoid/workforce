//! What the tests of wf-net share.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use wf_core::event::Event;
use wf_core::id::EventId;
use wf_core::identity::DeviceKey;
use wf_core::identity::Signature;
use wf_core::invite::JoinRefusal;
use wf_core::removal::Standing;
use wf_core::sync::{BatchReceived, Versions};
use wf_net::{LogError, SyncLog};
use wf_store::{EventStore, Replica};

/// A replica the tests reach into directly while the sync protocol runs against it.
pub struct SharedReplica<S: EventStore> {
    replica: Arc<Mutex<Replica<S>>>,
    /// The most events one question of the protocol was answered with.
    most_events_read: Arc<AtomicUsize>,
}

impl<S: EventStore> Clone for SharedReplica<S> {
    fn clone(&self) -> Self {
        Self {
            replica: Arc::clone(&self.replica),
            most_events_read: Arc::clone(&self.most_events_read),
        }
    }
}

impl<S: EventStore> SharedReplica<S> {
    pub fn new(replica: Replica<S>) -> Self {
        Self {
            replica: Arc::new(Mutex::new(replica)),
            most_events_read: Arc::default(),
        }
    }

    pub fn lock(&self) -> MutexGuard<'_, Replica<S>> {
        self.replica
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[allow(dead_code)] // Each test file compiles this module for itself.
    pub fn most_events_read(&self) -> usize {
        self.most_events_read.load(Ordering::Relaxed)
    }
}

impl<S: EventStore + Send> SyncLog for SharedReplica<S> {
    async fn versions(&self) -> Result<Versions, LogError> {
        Ok(self.lock().versions())
    }

    async fn ids_after(&self, theirs: &Versions) -> Result<Vec<EventId>, LogError> {
        self.lock().ids_after(theirs).map_err(LogError::new)
    }

    async fn events_by_id(&self, ids: &[EventId]) -> Result<Vec<Event>, LogError> {
        let events = self.lock().events_by_id(ids).map_err(LogError::new)?;
        self.most_events_read
            .fetch_max(events.len(), Ordering::Relaxed);
        Ok(events)
    }

    async fn receive(&self, events: Vec<Event>) -> Result<BatchReceived, LogError> {
        self.lock().receive_batch(events).map_err(LogError::new)
    }

    fn hear(&self, _: DeviceKey) {}

    async fn standing_of(&self, device: DeviceKey) -> Result<Standing, LogError> {
        Ok(self.lock().state().standing_of(device))
    }

    async fn check_join(
        &self,
        invite: EventId,
        device: DeviceKey,
        proof: Signature,
    ) -> Result<Result<(), JoinRefusal>, LogError> {
        Ok(self
            .lock()
            .state()
            .check_join(&invite, device, &proof, wf_store::now_ms()))
    }

    async fn fill_history(&self) -> Result<(), LogError> {
        self.lock().fill_history().map(drop).map_err(LogError::new)
    }

    async fn missing_parents(&self) -> Result<Vec<EventId>, LogError> {
        Ok(self.lock().missing_parents())
    }
}
