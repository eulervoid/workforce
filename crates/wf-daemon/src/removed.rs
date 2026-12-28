//! What a machine does that was removed from a workforce, by itself or with its member, as far as
//! it can learn of it.
//!
//! Its own log rarely says so: every device that knows of the removal refuses to sync. The refusal
//! brings what the principal signed instead, which is checked against the log here and kept next to
//! it, so that a restart and `wf status` know it too. From then on this machine runs no agents of
//! the workforce and dials nobody by itself; what is on its disk stays.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::watch;
use wf_core::encoding;
use wf_core::identity::{DeviceKey, PrincipalKey};
use wf_core::removal::SignedRemoval;
use wf_core::state::State;

use crate::peers::{PeerOutcome, PeerSync};
use crate::{Daemon, Loaded, StorageHandle};

/// The signed removal of this machine that another device refused it with, once one did.
#[derive(Clone, Debug)]
pub struct RemovalNotice {
    path: PathBuf,
    shown: Arc<watch::Sender<Option<SignedRemoval>>>,
}

impl RemovalNotice {
    /// The one kept at `path` ([`DataDir::removal_notice`](crate::DataDir::removal_notice)).
    pub fn at(path: PathBuf) -> Self {
        let kept = read(&path);
        Self {
            path,
            shown: Arc::new(watch::Sender::new(kept)),
        }
    }

    /// Who removed `own`, the device of this machine: as the log says in `state`, or else as
    /// another device showed. `None` while neither says so.
    pub fn removed_by(&self, state: &State, own: DeviceKey) -> Option<PrincipalKey> {
        if let Some(removal) = state.removal_of(own) {
            return Some(removal.by());
        }
        let shown = self.shown.borrow();
        let signed = shown.as_ref()?;
        state.shows_removal(signed, own).then_some(signed.by())
    }

    /// Takes in what the syncs in `results` came to: a removal of `own` that one of the devices
    /// showed is kept, if it is one.
    pub async fn hear(&self, storage: &StorageHandle, own: DeviceKey, results: &[PeerSync]) {
        for result in results {
            let PeerOutcome::Removed(signed) = &result.outcome else {
                continue;
            };
            let checked = signed.clone();
            let shows = storage
                .with(move |replica| replica.state().shows_removal(&checked, own))
                .await;
            if !shows.unwrap_or(false) || self.shown.borrow().as_ref() == Some(signed) {
                continue;
            }
            tracing::warn!("{} says that this machine was removed", result.label);
            let written = encoding::encode(signed)
                .map_err(std::io::Error::other)
                .and_then(|encoded| crate::data_dir::write_private(&self.path, &encoded));
            if let Err(error) = written {
                tracing::warn!("could not keep the removal of this machine: {error}");
            }
            self.shown.send_replace(Some(signed.clone()));
        }
    }

    /// Forgets a removal that the log came to say does not count, as when the device that wrote it
    /// was removed itself.
    fn forget(&self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            tracing::warn!("could not forget the removal of this machine: {error}");
        }
        self.shown.send_replace(None);
    }

    /// Changes when another device showed the removal.
    pub(crate) fn watch(&self) -> watch::Receiver<Option<SignedRemoval>> {
        self.shown.subscribe()
    }
}

fn read(path: &Path) -> Option<SignedRemoval> {
    encoding::decode(&std::fs::read(path).ok()?).ok()
}

impl Daemon {
    /// Whether this machine was removed from the workforce of `loaded`, as far as it knows.
    pub(crate) async fn is_removed(&self, loaded: &Loaded) -> bool {
        let (own, notice) = (self.device(), loaded.removal_notice.clone());
        let Ok(removed) = self
            .read(loaded, move |state| notice.removed_by(state, own).is_some())
            .await
        else {
            return false;
        };
        if !removed && loaded.removal_notice.shown.borrow().is_some() {
            loaded.removal_notice.forget();
        }
        removed
    }
}
