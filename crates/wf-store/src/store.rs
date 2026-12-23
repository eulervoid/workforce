use wf_core::encoding::EncodingError;
use wf_core::event::Event;
use wf_core::id::HashId;
use wf_core::id::{EventId, WorkforceId};
use wf_core::identity::DeviceKey;

/// The version of this wf, which it leaves in the stores and the snapshots it writes.
pub const WF_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The format of the store: its tables, and the version of the events in them. Bumped when either
/// changes.
pub const STORE_FORMAT: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error")]
    Database(#[from] redb::DatabaseError),
    #[error("transaction error")]
    Transaction(#[from] redb::TransactionError),
    #[error("table error")]
    Table(#[from] redb::TableError),
    #[error("storage error")]
    Storage(#[from] redb::StorageError),
    #[error("commit error")]
    Commit(#[from] redb::CommitError),
    #[error("stored data does not decode")]
    Corrupt(#[source] EncodingError),
    #[error("this workforce was written by an older wf (event version {0})")]
    OlderEvents(u16),
    #[error("this workforce was written by a newer wf (event version {0})")]
    NewerEvents(u16),
    #[error("the store holds workforce {}, not {}", .found.short(), .expected.short())]
    WrongWorkforce {
        expected: WorkforceId,
        found: WorkforceId,
    },
    #[error("the stored log is inconsistent: {0}")]
    Inconsistent(String),
    #[error(
        "this workforce was stored by an older wf (store format {format}, written by wf \
         {written_by}; this is wf {WF_VERSION}, which reads format {STORE_FORMAT})"
    )]
    OlderFormat { format: u32, written_by: String },
    #[error(
        "this workforce was stored by a newer wf (store format {format}, written by wf \
         {written_by}; this is wf {WF_VERSION}, which reads format {STORE_FORMAT})"
    )]
    NewerFormat { format: u32, written_by: String },
    #[error("the database is locked by another wf process")]
    Locked,
}

/// An event of another version is not damage: its bytes are what that version wrote.
impl From<EncodingError> for StoreError {
    fn from(error: EncodingError) -> Self {
        match error {
            EncodingError::OlderEvent(version) => Self::OlderEvents(version),
            EncodingError::NewerEvent(version) => Self::NewerEvents(version),
            error @ EncodingError::Postcard(_) => Self::Corrupt(error),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PendingChange<'a> {
    #[default]
    Keep,
    /// Events that are parked, and ids that left the pending set.
    Update {
        put: &'a [Event],
        remove: &'a [EventId],
    },
}

/// The snapshot is a folded state serialized by the replica; the store treats its bytes as opaque.
#[derive(Clone, Copy, Debug, Default)]
pub enum SnapshotChange<'a> {
    #[default]
    Keep,
    Replace(&'a [u8]),
}

/// Everything that changes in one transaction: appended events, pending set and snapshot.
#[derive(Clone, Copy, Debug, Default)]
pub struct Commit<'a> {
    pub append: &'a [Event],
    pub pending: PendingChange<'a>,
    pub snapshot: SnapshotChange<'a>,
}

/// The narrow interface the rest of the system depends on, so the backend can be swapped.
pub trait EventStore {
    fn event(&self, id: &EventId) -> Result<Option<Event>, StoreError>;

    /// The ids of the events of one author with `seq` greater than `after_seq`, in `(seq, id)`
    /// order. An equivocated feed yields every branch.
    fn feed_since(&self, author: &DeviceKey, after_seq: u64) -> Result<Vec<EventId>, StoreError>;

    /// How many events have been appended. Events are numbered in the order they were applied,
    /// which is not always a causal one: a fork takes in its history newest event first.
    fn log_len(&self) -> Result<u64, StoreError>;

    fn log_id(&self, position: u64) -> Result<Option<EventId>, StoreError>;

    /// The events appended at `position` and after, in order.
    fn log_since(&self, position: u64) -> Result<Vec<Event>, StoreError> {
        self.log_page(position, usize::MAX)
    }

    /// At most `limit` of the events appended at `position` and after, in order.
    fn log_page(&self, position: u64, limit: usize) -> Result<Vec<Event>, StoreError>;

    /// The events appended at each of `positions`, in the order given; a position beyond the
    /// log is an error.
    fn events_at(&self, positions: &[u64]) -> Result<Vec<Event>, StoreError> {
        positions
            .iter()
            .map(|position| {
                let id = self.log_id(*position)?.ok_or_else(|| {
                    StoreError::Inconsistent(format!("the log has no position {position}"))
                })?;
                self.event(&id)?.ok_or_else(|| {
                    StoreError::Inconsistent("the log points at a missing event".into())
                })
            })
            .collect()
    }

    fn pending(&self) -> Result<Vec<Event>, StoreError>;

    /// The bytes of the latest snapshot.
    fn snapshot(&self) -> Result<Option<Vec<u8>>, StoreError>;

    /// Atomic. Events are appended in the order they were applied, which is not always causal: a
    /// fork takes in the history it was made from starting with the newest event.
    fn commit(&self, commit: Commit<'_>) -> Result<(), StoreError>;
}

#[cfg(test)]
mod tests {
    use wf_core::event::EVENT_VERSION;

    use super::*;

    /// An event of another version does not decode, so its store is of another format.
    #[test]
    fn a_new_event_version_comes_with_a_new_store_format() {
        assert_eq!(
            (STORE_FORMAT, EVENT_VERSION),
            (2, 6),
            "`EVENT_VERSION` changed. Bump `STORE_FORMAT`, then update both here"
        );
    }
}
