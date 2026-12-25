//! Offered reviews: work is checked against the target of its item before a reviewer spends a review
//! on it, because another item may have merged since the work was submitted.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use wf_core::event::{CommentKind, Commented, EventBody};
use wf_core::id::{CommentId, HashId, TaskId};
use wf_core::identity::Actor;
use wf_core::inbox::Stale;
use wf_core::item::TaskState;
use wf_core::lifecycle::MergeFailure;
use wf_core::policy::{BranchName, ReviewStep};
use wf_core::session::CommitId;
use wf_vcs::{GitCli, MergeTree};

use super::{SessionError, blocking};
use crate::{Daemon, Loaded};

/// What the daemon remembers of checking offered reviews against the target. It lives in memory:
/// a restarted daemon cannot tell which principal reviews it already offered, so its first pass
/// keeps the ones that conflict in the inbox as stale instead of sending them back to work.
/// Only principal steps are remembered: an agent step never waits in the inbox.
pub(super) struct CheckedReviews {
    seen: BTreeSet<(TaskId, CommitId)>,
    /// What merging an offered commit into the target made, and the head of the target it was
    /// made against. It only changes when the commit or the head does, so `merge-tree` runs once
    /// for each pair.
    merges: BTreeMap<(TaskId, CommitId), (CommitId, MergeTree)>,
    first_pass: bool,
}

impl CheckedReviews {
    pub(super) fn new() -> Self {
        Self {
            seen: BTreeSet::new(),
            merges: BTreeMap::new(),
            first_pass: true,
        }
    }
}

/// An offered review with what the check needs to know of its item.
struct Offer {
    item: TaskId,
    commit: CommitId,
    step: ReviewStep,
    target: BranchName,
    /// The open change request of the daemon that says the work stopped merging.
    stale: Option<Stale>,
    /// Where the item goes back to when its work does not merge.
    after_conflict: Option<TaskState>,
}

impl Daemon {
    /// Checks that the work of every offered review merges into the target. What does not merge
    /// the first time it is offered goes back to work with a change request that names the files.
    /// What merged then and stopped merging while a principal waits to review it stays in the
    /// inbox, with the change request to say so since when; an agent step has no one waiting yet,
    /// so that goes back to work as well. Once such work merges again, the daemon resolves that
    /// change request. After a restart, the first pass counts every principal step as offered.
    pub(super) async fn check_offered_reviews(
        &self,
        loaded: &Loaded,
        repository: &Path,
        checked: &mut CheckedReviews,
    ) -> Result<(), SessionError> {
        let device = self.device();
        let Some((principal, offers, chains)) = self
            .read(loaded, move |state| {
                let principal = state.principal_of(&device)?;
                let offers: Vec<Offer> = state
                    .offered_reviews()
                    .into_iter()
                    .filter_map(|(item, commit, step)| {
                        Some(Offer {
                            item,
                            commit,
                            step,
                            target: state.target_of_id(item)?.clone(),
                            stale: state
                                .submission(item)
                                .and_then(|(_, submitted)| state.stale_since(item, submitted.hlc)),
                            after_conflict: state.after_failed_merge(item, MergeFailure::Conflict),
                        })
                    })
                    .collect();
                let chains: BTreeMap<BranchName, BTreeSet<CommitId>> = offers
                    .iter()
                    .map(|offer| (offer.target.clone(), state.chain_commits(&offer.target)))
                    .collect();
                Some((principal, offers, chains))
            })
            .await?
        else {
            return Ok(());
        };
        let mut heads = BTreeMap::new();
        for target in chains.keys() {
            let (repository, branch) = (repository.to_path_buf(), target.clone());
            let head =
                blocking(move || GitCli::open(&repository)?.branch_head(branch.as_str())).await?;
            match head {
                Ok(head) => {
                    heads.insert(target.clone(), head);
                }
                // Reviews of work into the other targets are checked all the same.
                Err(error) => tracing::warn!(
                    "could not check the offered reviews against {target}: {}",
                    crate::explain(&error)
                ),
            }
        }
        let after_restart = std::mem::take(&mut checked.first_pass);
        let is_offered = |item: TaskId, commit: CommitId| {
            offers
                .iter()
                .any(|offer| offer.item == item && offer.commit == commit)
        };
        checked
            .seen
            .retain(|(item, commit)| is_offered(*item, *commit));
        checked
            .merges
            .retain(|(item, commit), _| is_offered(*item, *commit));
        for Offer {
            item,
            commit,
            step,
            target,
            stale,
            after_conflict,
        } in offers
        {
            let (Some(&head), Some(chain)) = (heads.get(&target), chains.get(&target)) else {
                // Offered before the restart all the same, for when the target is there.
                if after_restart && matches!(step, ReviewStep::Principal) {
                    checked.seen.insert((item, commit));
                }
                continue;
            };
            let merges = match checked.merges.get(&(item, commit)) {
                Some((checked_head, merges)) if *checked_head == head => Ok(Some(merges.clone())),
                _ => {
                    let (repository, target) = (repository.to_path_buf(), target.clone());
                    let chain = chain.clone();
                    let merges = blocking(move || {
                        let git = GitCli::open(&repository)?;
                        if !git.missing_commits(&[commit])?.is_empty() {
                            return Ok(None);
                        }
                        git.merge_tree(target.as_str(), commit, &chain).map(Some)
                    })
                    .await?;
                    if let Ok(Some(merges)) = &merges {
                        checked
                            .merges
                            .insert((item, commit), (head, merges.clone()));
                    }
                    merges
                }
            };
            let paths = match merges {
                // The event arrives before the commit it names. The dispatcher checks again once
                // the commit is here, and `wf status` names one that no device could give.
                Ok(None) => {
                    tracing::debug!(
                        "#{}: {} has not arrived yet, so whether it merges into {target} is checked later",
                        item.short(),
                        commit.short()
                    );
                    // Offered before the restart all the same, for when the commit is there.
                    if after_restart && matches!(step, ReviewStep::Principal) {
                        checked.seen.insert((item, commit));
                    }
                    continue;
                }
                Ok(Some(MergeTree::Landed { .. } | MergeTree::Clean { .. })) => {
                    if matches!(step, ReviewStep::Principal) && checked.seen.insert((item, commit))
                    {
                        tracing::info!("#{}: merges into {target}", item.short());
                        self.reviews_found_merging
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    if let Some(stale) = stale {
                        self.author(
                            loaded,
                            Actor::Daemon(principal),
                            EventBody::Commented(Commented {
                                resolves: vec![stale.comment],
                                ..Commented::plain(
                                    item.into(),
                                    format!("Merges into {target} again."),
                                )
                            }),
                        )
                        .await?;
                    }
                    continue;
                }
                Ok(Some(MergeTree::Conflict { paths })) => paths,
                // The merge tells, once the principal has settled the target.
                Ok(Some(MergeTree::Rewritten)) => continue,
                Err(error) => {
                    tracing::warn!(
                        "could not check whether #{} merges into {target}: {}",
                        item.short(),
                        crate::explain(&error)
                    );
                    continue;
                }
            };
            let first_offer =
                matches!(step, ReviewStep::Principal) && checked.seen.insert((item, commit));
            let stale = match step {
                ReviewStep::Principal if after_restart || !first_offer => {
                    if stale.is_some() {
                        continue;
                    }
                    true
                }
                ReviewStep::Principal | ReviewStep::Agent { .. } => false,
            };
            let text = format!(
                "Merging into {target} conflicts in {}. Rebase the branch onto {target} and resolve the conflicts; its submission rebases it.",
                paths.join(", ")
            );
            let written = self
                .author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Commented(Commented {
                        kind: CommentKind::ChangeRequest,
                        ..Commented::plain(item.into(), text)
                    }),
                )
                .await?;
            tracing::info!("#{}: does not merge into {target}", item.short());
            if stale {
                continue;
            }
            if let Some(open) = after_conflict {
                let because = Some(CommentId::from(written.id()));
                self.move_task(loaded, principal, item, open, because, None)
                    .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use tracing::instrument::WithSubscriber;
    use wf_core::testing::create_reviewed;

    use super::*;
    use crate::runner::testing::Scene;

    /// What the daemon logs while it checks the offered reviews once. Made before the work is
    /// submitted, because the dispatcher of the scene checks the same work without this log:
    /// with a single `Dispatch` alive, `tracing` asks only the thread that reaches a log line
    /// first whether anyone wants it, and turns the line off for every thread if that one has
    /// no subscriber. With two alive it asks both.
    struct CheckLog {
        dispatch: tracing::Dispatch,
        _second: tracing::Dispatch,
        file: tempfile::NamedTempFile,
    }

    impl CheckLog {
        fn new() -> Self {
            let file = tempfile::NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file.reopen().unwrap()))
                .finish();
            Self {
                dispatch: tracing::Dispatch::new(subscriber),
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new()),
                file,
            }
        }

        async fn of_a_check(&self, scene: &Scene) -> String {
            scene
                .daemon
                .check_offered_reviews(&scene.loaded, &scene.bare(), &mut CheckedReviews::new())
                .with_subscriber(self.dispatch.clone())
                .await
                .unwrap();
            std::fs::read_to_string(self.file.path()).unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_still_on_its_way_is_checked_once_it_arrives_without_a_warning() {
        let log = CheckLog::new();
        let mut scene = Scene::new().await;
        let work = scene.repository.work("work", "file.txt", "work\n");
        scene.repository.work("other", "file.txt", "other\n");
        scene.push("other");
        let (item, _) = scene
            .submitted_as(create_reviewed("work", "light"), work)
            .await;

        let logged = log.of_a_check(&scene).await;
        assert!(!logged.contains("WARN"), "{logged}");
        assert_eq!(scene.comments(item).await, []);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        while scene.loaded.commits.awaited().is_empty() {
            assert!(tokio::time::Instant::now() < deadline, "work is awaited");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        scene.fetch("work", "refs/test/work");
        scene.loaded.commits.copied_here();
        scene
            .wait_for("the work goes back for its conflict", |state| {
                state
                    .live_tasks()
                    .any(|task| task.id() == item && task.state() == TaskState::Open)
            })
            .await;
        let comments = scene.comments(item).await;
        assert!(
            comments
                .iter()
                .any(|(_, text)| text.contains("conflicts in file.txt")),
            "{comments:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_that_is_here_but_cannot_be_checked_is_warned_of() {
        let log = CheckLog::new();
        let mut scene = Scene::new().await;
        let work = scene.commit("work");
        // The commit is here, but the repository lost its tree.
        let tree = GitCli::open(&scene.bare())
            .unwrap()
            .tree_of(work)
            .unwrap()
            .to_string();
        let object = scene
            .bare()
            .join("objects")
            .join(&tree[..2])
            .join(&tree[2..]);
        std::fs::remove_file(object).unwrap();
        scene
            .submitted_as(create_reviewed("work", "light"), work)
            .await;

        let logged = log.of_a_check(&scene).await;
        assert!(
            logged.contains("WARN") && logged.contains("could not check whether"),
            "{logged}"
        );
    }
}
