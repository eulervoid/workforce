//! Why the store of a workforce does not open, and what to do about it.

use std::path::{Path, PathBuf};

use redb::StorageError;
use wf_core::id::WorkforceId;
use wf_core::remedy::{Remedy, Step};

use crate::{RedbStore, Replica, StoreError};

/// Why the store at `path` does not open. It reads as the [`StoreError`] it is; the path is for
/// what to do about it.
#[derive(Debug)]
pub struct OpenError {
    path: PathBuf,
    error: StoreError,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

impl OpenError {
    /// Says that an error is of the store at `path`.
    pub fn at(path: &Path) -> impl Fn(StoreError) -> Self {
        move |error| Self {
            path: path.to_path_buf(),
            error,
        }
    }

    /// What to do about it. A store another version wrote is whole, and only one that is damaged
    /// is moved away.
    pub fn remedy(&self) -> Option<Remedy> {
        let stop = || Step::run("stop the daemon, if it runs", "wf daemon stop");
        let resign = || {
            Step::run(
                "sign it again with this one",
                "wf import --resign old.jsonl",
            )
        };
        let to = "move it to this version";
        match &self.error {
            StoreError::OlderEvents(_) => Some(Remedy::in_order(
                to,
                [
                    stop(),
                    Step::run("export it with the older wf", "wf export > old.jsonl"),
                    resign(),
                ],
            )),
            StoreError::OlderFormat { written_by, .. } => Some(Remedy::in_order(
                to,
                [
                    stop(),
                    Step::run(
                        format!("export it with wf {written_by}"),
                        "wf export > old.jsonl",
                    ),
                    resign(),
                    Step::run(
                        format!(
                            "only if that says its events are of this version: move {} away and \
                             import it as it is",
                            self.path.display()
                        ),
                        "wf import old.jsonl",
                    ),
                ],
            )),
            StoreError::NewerEvents(_) => {
                Some(Remedy::new("use the wf that wrote it, or a newer one"))
            }
            StoreError::NewerFormat { written_by, .. } => {
                Some(Remedy::new(format!("use wf {written_by} or a newer one")))
            }
            StoreError::Locked => Some(Remedy::new("try again once that process has ended")),
            StoreError::Corrupt(_) | StoreError::Inconsistent(_) => Some(self.restore()),
            StoreError::Database(redb::DatabaseError::Storage(error))
            | StoreError::Transaction(redb::TransactionError::Storage(error))
            | StoreError::Table(redb::TableError::Storage(error))
            | StoreError::Commit(redb::CommitError::Storage(error))
            | StoreError::Storage(error)
                if is_damage(error) =>
            {
                Some(self.restore())
            }
            StoreError::Database(_)
            | StoreError::Transaction(_)
            | StoreError::Table(_)
            | StoreError::Commit(_)
            | StoreError::Storage(_)
            | StoreError::WrongWorkforce { .. } => None,
        }
    }

    fn restore(&self) -> Remedy {
        Remedy::in_order(
            "get the workforce back",
            [
                Step::run("stop the daemon, if it runs", "wf daemon stop"),
                Step::new(format!("move {} away", self.path.display())),
                Step::run(
                    "import an export of it, or join it again from another device",
                    "wf import backup.jsonl",
                ),
            ],
        )
    }
}

/// Whether what the file holds is wrong, rather than that it cannot be read or written now.
fn is_damage(error: &StorageError) -> bool {
    match error {
        StorageError::Corrupted(_) => true,
        // What redb says of a file that is none of its own.
        StorageError::Io(error) => error.kind() == std::io::ErrorKind::InvalidData,
        _ => false,
    }
}

impl Replica<RedbStore> {
    /// Opens the store at `path`, which is made when there is none, as a replica of `workforce`.
    pub fn open_at(path: &Path, workforce: WorkforceId) -> Result<Self, OpenError> {
        RedbStore::open(path)
            .and_then(|store| Self::open(store, workforce))
            .map_err(OpenError::at(path))
    }

    /// [`Self::open_at`], ignoring any snapshot ([`Self::refold`]).
    pub fn refold_at(path: &Path, workforce: WorkforceId) -> Result<Self, OpenError> {
        RedbStore::open(path)
            .and_then(|store| Self::refold(store, workforce))
            .map_err(OpenError::at(path))
    }
}
