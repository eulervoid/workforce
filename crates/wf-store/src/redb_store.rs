use std::cmp::Ordering;
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use redb::{
    Database, DatabaseError, MultimapTableDefinition, ReadableDatabase, ReadableMultimapTable,
    ReadableTable, ReadableTableMetadata, TableDefinition,
};
use wf_core::event::Event;
use wf_core::id::{EventId, HashId};
use wf_core::identity::DeviceKey;

use crate::store::{
    Commit, EventStore, PendingChange, STORE_FORMAT, SnapshotChange, StoreError, WF_VERSION,
};

const EVENTS: TableDefinition<[u8; 32], &[u8]> = TableDefinition::new("events");
/// `(author, seq)` to the ids of the events there: more than one when a feed has equivocated.
const FEEDS: MultimapTableDefinition<([u8; 32], u64), [u8; 32]> =
    MultimapTableDefinition::new("feeds");
/// Position to event id, in the order events were applied.
const LOG: TableDefinition<u64, [u8; 32]> = TableDefinition::new("log");
const PENDING: TableDefinition<[u8; 32], &[u8]> = TableDefinition::new("pending");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// The row of [`META`] that holds the snapshot.
const SNAPSHOT: &str = "snapshot";
/// The row of [`META`] that holds the format, as a little-endian `u32`. Every version has to read
/// this row and the next one, so neither ever changes.
const FORMAT: &str = "format";
/// The row of [`META`] that holds the version of the wf that opened the store last, as text.
const WRITTEN_BY: &str = "written_by";
/// Where stores written before the snapshot moved into [`META`] kept it; removed on open.
const OLD_SNAPSHOTS: TableDefinition<[u8; 32], &[u8]> = TableDefinition::new("snapshots");
const OLD_LATEST_SNAPSHOT: &str = "latest_snapshot";

/// Another `wf` process holds the single-writer lock: retry briefly before giving up.
const LOCK_ATTEMPTS: u32 = 12;
const LOCK_FIRST_WAIT: Duration = Duration::from_millis(10);

pub struct RedbStore {
    database: Database,
}

impl RedbStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_waiting(path, || {})
    }

    /// [`Self::open`], calling `on_locked` each time it finds the lock held, before it waits.
    fn open_waiting(
        path: impl AsRef<Path>,
        mut on_locked: impl FnMut(),
    ) -> Result<Self, StoreError> {
        let mut wait = LOCK_FIRST_WAIT;
        for attempt in 1..=LOCK_ATTEMPTS {
            match Database::create(path.as_ref()) {
                Ok(database) => {
                    let store = Self { database };
                    store.create_tables()?;
                    return Ok(store);
                }
                Err(DatabaseError::DatabaseAlreadyOpen) if attempt < LOCK_ATTEMPTS => {
                    on_locked();
                    sleep(wait);
                    wait = (wait * 2).min(Duration::from_millis(400));
                }
                Err(DatabaseError::DatabaseAlreadyOpen) => return Err(StoreError::Locked),
                Err(error) => return Err(error.into()),
            }
        }
        Err(StoreError::Locked)
    }

    /// A store that lives and dies with the process, for tests and simulations.
    pub fn in_memory() -> Result<Self, StoreError> {
        let database =
            Database::builder().create_with_backend(redb::backends::InMemoryBackend::new())?;
        let store = Self { database };
        store.create_tables()?;
        Ok(store)
    }

    /// Refuses a store of another format before anything in it changes.
    fn create_tables(&self) -> Result<(), StoreError> {
        let transaction = self.database.begin_write()?;
        {
            let mut meta = transaction.open_table(META)?;
            check_format(&meta)?;
            // A store from before the format was recorded may hold events of an older version.
            // It is not of this format then, and reading its log says so.
            let events = transaction.open_table(EVENTS)?;
            let log = transaction.open_table(LOG)?;
            let first = log.first()?.map(|(_, id)| id.value());
            let first = first.map(|id| events.get(id)).transpose()?.flatten();
            if first.is_none_or(|bytes| Event::decode(bytes.value()).is_ok()) {
                meta.insert(FORMAT, STORE_FORMAT.to_le_bytes().as_slice())?;
                meta.insert(WRITTEN_BY, WF_VERSION.as_bytes())?;
            }
        }
        transaction.open_multimap_table(FEEDS)?;
        transaction.open_table(PENDING)?;
        transaction.open_table(META)?.remove(OLD_LATEST_SNAPSHOT)?;
        transaction.delete_table(OLD_SNAPSHOTS)?;
        transaction.commit()?;
        Ok(())
    }
}

fn check_format(meta: &impl ReadableTable<&'static str, &'static [u8]>) -> Result<(), StoreError> {
    let Some(format) = meta.get(FORMAT)? else {
        return Ok(());
    };
    let format = <[u8; 4]>::try_from(format.value())
        .map(u32::from_le_bytes)
        .map_err(|_| StoreError::Inconsistent("the format of the store is not a number".into()))?;
    let written_by = meta.get(WRITTEN_BY)?.map_or_else(
        || "of an unknown version".to_string(),
        |version| String::from_utf8_lossy(version.value()).into_owned(),
    );
    match format.cmp(&STORE_FORMAT) {
        Ordering::Less => Err(StoreError::OlderFormat { format, written_by }),
        Ordering::Equal => Ok(()),
        Ordering::Greater => Err(StoreError::NewerFormat { format, written_by }),
    }
}

fn decode_all<'a>(
    rows: impl Iterator<
        Item = Result<
            (
                redb::AccessGuard<'a, [u8; 32]>,
                redb::AccessGuard<'a, &'static [u8]>,
            ),
            redb::StorageError,
        >,
    >,
) -> Result<Vec<Event>, StoreError> {
    rows.map(|row| {
        let (_, bytes) = row?;
        Ok(Event::decode(bytes.value())?)
    })
    .collect()
}

impl EventStore for RedbStore {
    fn event(&self, id: &EventId) -> Result<Option<Event>, StoreError> {
        let transaction = self.database.begin_read()?;
        let events = transaction.open_table(EVENTS)?;
        let Some(bytes) = events.get(*id.as_bytes())? else {
            return Ok(None);
        };
        Ok(Some(Event::decode(bytes.value())?))
    }

    fn feed_since(&self, author: &DeviceKey, after_seq: u64) -> Result<Vec<Event>, StoreError> {
        let transaction = self.database.begin_read()?;
        let feeds = transaction.open_multimap_table(FEEDS)?;
        let events = transaction.open_table(EVENTS)?;
        let author = *author.as_bytes();
        let mut result = Vec::new();
        for row in feeds.range((author, after_seq.saturating_add(1))..=(author, u64::MAX))? {
            let (_, ids) = row?;
            for id in ids {
                let bytes = events.get(id?.value())?.ok_or_else(|| {
                    StoreError::Inconsistent("a feed points at a missing event".into())
                })?;
                result.push(Event::decode(bytes.value())?);
            }
        }
        Ok(result)
    }

    fn log_len(&self) -> Result<u64, StoreError> {
        let transaction = self.database.begin_read()?;
        Ok(transaction.open_table(LOG)?.len()?)
    }

    fn log_id(&self, position: u64) -> Result<Option<EventId>, StoreError> {
        let transaction = self.database.begin_read()?;
        Ok(transaction
            .open_table(LOG)?
            .get(position)?
            .map(|id| EventId::from_bytes(id.value())))
    }

    fn log_page(&self, position: u64, limit: usize) -> Result<Vec<Event>, StoreError> {
        let transaction = self.database.begin_read()?;
        let log = transaction.open_table(LOG)?;
        let events = transaction.open_table(EVENTS)?;
        let mut result = Vec::new();
        for row in log.range(position..)?.take(limit) {
            let (_, id) = row?;
            let bytes = events.get(id.value())?.ok_or_else(|| {
                StoreError::Inconsistent("the log points at a missing event".into())
            })?;
            result.push(Event::decode(bytes.value())?);
        }
        Ok(result)
    }

    fn events_at(&self, positions: &[u64]) -> Result<Vec<Event>, StoreError> {
        let transaction = self.database.begin_read()?;
        let log = transaction.open_table(LOG)?;
        let events = transaction.open_table(EVENTS)?;
        positions
            .iter()
            .map(|position| {
                let id = log.get(*position)?.ok_or_else(|| {
                    StoreError::Inconsistent(format!("the log has no position {position}"))
                })?;
                let bytes = events.get(id.value())?.ok_or_else(|| {
                    StoreError::Inconsistent("the log points at a missing event".into())
                })?;
                Ok(Event::decode(bytes.value())?)
            })
            .collect()
    }

    fn pending(&self) -> Result<Vec<Event>, StoreError> {
        let transaction = self.database.begin_read()?;
        decode_all(transaction.open_table(PENDING)?.iter()?)
    }

    fn snapshot(&self) -> Result<Option<Vec<u8>>, StoreError> {
        let transaction = self.database.begin_read()?;
        let meta = transaction.open_table(META)?;
        Ok(meta.get(SNAPSHOT)?.map(|bytes| bytes.value().to_vec()))
    }

    fn commit(&self, commit: Commit<'_>) -> Result<(), StoreError> {
        let transaction = self.database.begin_write()?;
        {
            let mut events = transaction.open_table(EVENTS)?;
            let mut feeds = transaction.open_multimap_table(FEEDS)?;
            let mut log = transaction.open_table(LOG)?;
            for (position, event) in (log.len()?..).zip(commit.append) {
                let encoded = event.encode()?;
                let id = EventId::of(&encoded);
                events.insert(*id.as_bytes(), encoded.as_slice())?;
                feeds.insert(
                    (*event.content.author.as_bytes(), event.content.seq),
                    *id.as_bytes(),
                )?;
                log.insert(position, *id.as_bytes())?;
            }
        }
        if let PendingChange::Update { put, remove } = commit.pending {
            let mut pending = transaction.open_table(PENDING)?;
            for id in remove {
                pending.remove(*id.as_bytes())?;
            }
            for event in put {
                let encoded = event.encode()?;
                pending.insert(*EventId::of(&encoded).as_bytes(), encoded.as_slice())?;
            }
        }
        match commit.snapshot {
            SnapshotChange::Keep => {}
            SnapshotChange::Replace(bytes) => {
                transaction.open_table(META)?.insert(SNAPSHOT, bytes)?;
            }
        }
        transaction.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_handle_waits_for_the_lock() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("store.redb");
        let first = RedbStore::open(&path).unwrap();
        let (found_locked, locked) = std::sync::mpsc::channel();
        // Released once the second open found it held, or once that open returned.
        let holder = std::thread::spawn(move || {
            let _ = locked.recv();
            drop(first);
        });
        let second = RedbStore::open_waiting(&path, move || {
            let _ = found_locked.send(());
        });
        holder.join().unwrap();
        assert!(second.is_ok(), "the retry outlasts a short-lived writer");
    }
}
