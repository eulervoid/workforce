//! What the sync protocol needs from a replica, so the same protocol runs against a replica
//! opened in this process or one owned by the daemon's storage task.

use std::future::Future;

use wf_core::event::Event;
use wf_core::id::EventId;
use wf_core::identity::{DeviceKey, Signature};
use wf_core::invite::JoinRefusal;
use wf_core::removal::Standing;
use wf_core::sync::{BatchReceived, Versions};

#[derive(Debug, thiserror::Error)]
#[error("the local log failed")]
pub struct LogError(#[source] Box<dyn std::error::Error + Send + Sync>);

impl LogError {
    pub fn new(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self(Box::new(error))
    }
}

pub trait SyncLog: Send + Sync {
    fn versions(&self) -> impl Future<Output = Result<Versions, LogError>> + Send;

    /// The ids of everything the peer lacks given its versions, in an order every event follows its
    /// parents.
    fn ids_after(
        &self,
        theirs: &Versions,
    ) -> impl Future<Output = Result<Vec<EventId>, LogError>> + Send;

    /// The applied events among `ids`.
    fn events_by_id(
        &self,
        ids: &[EventId],
    ) -> impl Future<Output = Result<Vec<Event>, LogError>> + Send;

    fn receive(
        &self,
        events: Vec<Event>,
    ) -> impl Future<Output = Result<BatchReceived, LogError>> + Send;

    /// Notes that `device` is there: it is at the other end of a connection just made to sync.
    fn hear(&self, device: DeviceKey);

    /// What `device` is to this workforce.
    fn standing_of(
        &self,
        device: DeviceKey,
    ) -> impl Future<Output = Result<Standing, LogError>> + Send;

    /// The handshake rules for letting a device join with an invite, at the log's current time.
    fn check_join(
        &self,
        invite: EventId,
        device: DeviceKey,
        proof: Signature,
    ) -> impl Future<Output = Result<Result<(), JoinRefusal>, LogError>> + Send;

    /// Takes in the history of the workforce this one was forked from that parked events are
    /// waiting for, when it is on this machine.
    fn fill_history(&self) -> impl Future<Output = Result<(), LogError>> + Send;

    /// Parents of parked events that are not known yet.
    fn missing_parents(&self) -> impl Future<Output = Result<Vec<EventId>, LogError>> + Send;
}
