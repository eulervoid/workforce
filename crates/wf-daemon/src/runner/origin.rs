//! Fetching the targets of the origin in merge mode `origin` (SPEC §10), on the devices that meet
//! `[merge] requires`. What a fetch brings is written into the log by the follower of the targets
//! (`target.rs`), as a push of the principal is in merge mode `local`. An origin that cannot be
//! reached is one fault of the machine, not a comment per item.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use wf_core::id::WorkforceId;
use wf_core::identity::DeviceKey;
use wf_core::policy::{BranchName, MergeMode, RemoteUrl};
use wf_core::state::State;
use wf_vcs::VcsError;

use super::target::FetchedTarget;
use super::{SessionError, blocking};
use crate::{Daemon, Loaded};

/// How often the targets of the origin are fetched. Nothing announces their moves.
pub(super) const FETCH_ORIGIN: Duration = Duration::from_secs(60);

/// The origin this device follows, with the targets work goes into: in merge mode `origin` on a
/// device that meets `[merge] requires`, which are those with the credentials for it.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Followed {
    pub(super) repository: RemoteUrl,
    pub(super) targets: BTreeSet<BranchName>,
}

pub(super) fn followed_origin(state: &State, own: DeviceKey) -> Option<Followed> {
    let merge = &state.policy()?.policy.merge;
    match &merge.mode {
        MergeMode::Origin { repository, .. } if state.may_merge(own) => Some(Followed {
            repository: repository.clone(),
            targets: state.targets_in_use().into_iter().cloned().collect(),
        }),
        MergeMode::Origin { .. } | MergeMode::Local => None,
    }
}

/// Fetches the targets of the origin of a workforce every [`FETCH_ORIGIN`], and at once when the
/// policy names another origin or a task another target, for as long as the daemon runs and its
/// storage does; after each fetch the follower of the targets runs.
pub(crate) async fn run_origin(daemon: Weak<Daemon>, workforce: WorkforceId, loaded: Arc<Loaded>) {
    let Some(mut halted) = daemon.upgrade().map(|strong| strong.halted.subscribe()) else {
        return;
    };
    let mut heads = loaded.storage.watch_heads();
    let mut fetch = tokio::time::interval(FETCH_ORIGIN);
    fetch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fetched_from: Option<Followed> = None;
    loop {
        let log_changed = tokio::select! {
            changed = heads.changed() => {
                if changed.is_err() {
                    return;
                }
                heads.borrow_and_update();
                true
            }
            () = async { let _ = halted.wait_for(|halted| *halted).await; } => return,
            _ = fetch.tick() => false,
        };
        let Some(strong) = daemon.upgrade() else {
            return;
        };
        let own = strong.device();
        let followed = strong
            .read(&loaded, move |state| followed_origin(state, own))
            .await
            .ok()
            .flatten();
        // A change of the log fetches only when it changes what is followed.
        if log_changed && followed == fetched_from {
            continue;
        }
        fetched_from = followed.clone();
        let Some(followed) = followed else {
            strong.faults.origin_reached(workforce);
            continue;
        };
        match strong.fetch_origin(workforce, &loaded, followed).await {
            Ok(()) => {
                strong.faults.origin_reached(workforce);
                loaded.targets.origin_fetched.notify_one();
            }
            Err(SessionError::Vcs(VcsError::Origin { command, stderr })) => {
                let what = format!("`git {command}`: {stderr}");
                strong.faults.note_origin_unreachable(workforce, what);
            }
            Err(error) => tracing::warn!(
                "could not fetch the targets of the origin: {}",
                crate::explain(&error)
            ),
        }
    }
}

impl Daemon {
    /// Makes the origin the remote `origin` of `<wf>/git` and fetches its targets. One the origin
    /// does not have keeps none of the others from being fetched.
    pub(super) async fn fetch_origin(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        followed: Followed,
    ) -> Result<(), SessionError> {
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Ok(());
        };
        let found = blocking(move || {
            git.set_origin(followed.repository.as_str())?;
            followed
                .targets
                .into_iter()
                .map(|target| {
                    let found = match git.fetch_origin_branch(target.as_str())? {
                        Some(_) => FetchedTarget::AtOrigin,
                        None => FetchedTarget::NotAtOrigin,
                    };
                    Ok::<_, VcsError>((target, found))
                })
                .collect::<Result<BTreeMap<_, _>, _>>()
        })
        .await??;
        loaded.targets.fetched(found);
        Ok(())
    }
}
