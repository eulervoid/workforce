//! Why something failed, as it is told to whoever asked: what is wrong with its causes, and what
//! to do about it. What the daemon answers with when a call fails, since the error itself does not
//! cross the socket.

use std::error::Error;

use serde::{Deserialize, Serialize};
use wf_core::claims::ItemClaimed;
use wf_core::graph::Blocked;
use wf_core::remedy::{Advised, Remedy};
use wf_core::resign::ResignError;
use wf_core::review::NotReviewable;
use wf_core::state::BuildError;
use wf_core::validate::PolicyViolation;
use wf_store::{AuthorError, OpenError};
use wf_vcs::{ForgeError, VcsError};

use crate::DaemonError;
use crate::client::ClientError;
use crate::data_dir::DataDirError;
use crate::proto::ProtoError;
use crate::runner::SessionError;

/// An error that is told but not matched on. It is an error with the same causes as the one it was
/// made of.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failure {
    problem: Problem,
    remedy: Option<Remedy>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
struct Problem {
    message: String,
    #[source]
    cause: Option<Box<Problem>>,
}

impl Failure {
    pub fn of(error: &(dyn Error + 'static)) -> Self {
        let mut causes = wf_core::error_messages(error).into_iter().rev();
        let innermost = Problem {
            message: causes.next().unwrap_or_default(),
            cause: None,
        };
        Self {
            problem: causes.fold(innermost, |cause, message| Problem {
                message,
                cause: Some(Box::new(cause)),
            }),
            remedy: remedy_of(error),
        }
    }

    pub fn remedy(&self) -> Option<Remedy> {
        self.remedy.clone()
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            problem: Problem {
                message,
                cause: None,
            },
            remedy: None,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.problem.fmt(formatter)
    }
}

impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.problem.source()
    }
}

/// What to do about `error`: what the outermost of it and its causes that knows says.
pub fn remedy_of(error: &(dyn Error + 'static)) -> Option<Remedy> {
    std::iter::successors(Some(error), |&error| error.source()).find_map(own_remedy)
}

/// What `error` itself, whatever of the types with a remedy it is, says to do.
fn own_remedy(error: &(dyn Error + 'static)) -> Option<Remedy> {
    fn of<E: Error + 'static>(
        error: &(dyn Error + 'static),
        remedy: impl Fn(&E) -> Option<Remedy>,
    ) -> Option<Remedy> {
        error.downcast_ref::<E>().and_then(remedy)
    }
    of(error, Failure::remedy)
        .or_else(|| of(error, |advised: &Advised| Some(advised.remedy.clone())))
        .or_else(|| of(error, ClientError::remedy))
        .or_else(|| of(error, ProtoError::remedy))
        .or_else(|| of(error, DataDirError::remedy))
        .or_else(|| of(error, DaemonError::remedy))
        .or_else(|| of(error, SessionError::remedy))
        .or_else(|| of(error, OpenError::remedy))
        .or_else(|| of(error, AuthorError::remedy))
        .or_else(|| of(error, BuildError::remedy))
        .or_else(|| of(error, PolicyViolation::remedy))
        .or_else(|| of(error, NotReviewable::remedy))
        .or_else(|| of(error, Blocked::remedy))
        .or_else(|| of(error, |claimed: &ItemClaimed| Some(claimed.remedy())))
        .or_else(|| of(error, ResignError::remedy))
        .or_else(|| of(error, VcsError::remedy))
        .or_else(|| of(error, ForgeError::remedy))
}

/// `error` with its causes and what to do about it on one line, for the log and for whatever else
/// has one line: `outer: inner; start it: `wf daemon start``.
pub fn explain(error: &(dyn Error + 'static)) -> String {
    let chain = wf_core::error_chain(error);
    match remedy_of(error) {
        Some(remedy) => format!("{chain}; {remedy}"),
        None => chain,
    }
}

#[cfg(test)]
mod tests {
    use wf_core::testing::Fixture;
    use wf_store::{Replica, StoreError};

    use super::*;

    #[test]
    fn a_failure_keeps_the_causes_and_the_remedy_of_the_error() {
        let error = DataDirError::Client(ClientError::from(ProtoError::VersionMismatch {
            daemon: 1,
            client: 2,
        }));
        let failure = Failure::of(&error);
        assert_eq!(explain(&failure), explain(&error));
        assert!(explain(&failure).ends_with("`wf daemon restart`"));
        let io = ProtoError::from(std::io::Error::other("broken"));
        assert_eq!(
            wf_core::error_chain(&Failure::of(&io)),
            "socket failed: broken"
        );
    }

    /// The advice of the daemon log for a store that does not open.
    fn advice(error: StoreError) -> String {
        let path = std::path::Path::new("/data/store.redb");
        explain(&DaemonError::from(OpenError::at(path)(error)))
    }

    #[test]
    fn only_a_damaged_store_is_to_be_moved_away() {
        let older = advice(StoreError::OlderEvents(3));
        assert!(older.contains("wf import --resign"), "{older}");
        assert!(!older.contains("away"), "{older}");
        let damaged = advice(StoreError::Inconsistent("a gap".into()));
        assert!(damaged.contains("move /data/store.redb away"), "{damaged}");
        assert!(!damaged.contains("--resign"), "{damaged}");
    }

    #[test]
    fn a_file_that_is_no_store_is_damaged() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("store.redb");
        std::fs::write(&path, vec![7; 8192]).unwrap();
        let Err(error) = Replica::open_at(&path, Fixture::new(1).workforce()) else {
            panic!("a file of another kind opened");
        };
        let said = explain(&error);
        assert!(
            said.contains(&format!("move {} away", path.display())),
            "{said}"
        );
    }
}
