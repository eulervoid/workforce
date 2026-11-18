//! Merging reviewed work into the target branch.

use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use wf_core::event::{CommentKind, Commented, EventBody, MergeClaimed, Merged};
use wf_core::id::{CommentId, HashId, ItemId, SessionId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey, PrincipalKey};
use wf_core::item::{ItemEntry, ItemState};
use wf_core::lifecycle::{MergeFailure, MergePlan};
use wf_core::name::CommandName;
use wf_core::policy::MergeMode;
use wf_core::review::PendingMerge;
use wf_core::session::CommitId;
use wf_vcs::{CommitSigning, GitCli, MergeOutcome, MergeTree};

use super::check::CheckStage;
use super::target::TargetAt;
use super::{SessionError, blocking};
use crate::machine_config::MergeSigningConfig;
use crate::peers::{peers_of, sync_all};
use crate::{Daemon, Loaded};

/// How often a merge that found the target moved is tried again before giving up for now.
const MERGE_ATTEMPTS: usize = 3;

/// How long a device that claimed a merge waits at most to hear from the others that are there.
const CLAIM_SETTLE: Duration = Duration::from_secs(5);

/// Whether a merge is the first try of a piece of work, or one more try of work that waited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Attempt {
    /// Made as the session that did the work ends, so the item moves for that session.
    First { session: SessionId },
    /// Waiting again is not worth another comment.
    Retry,
}

impl Attempt {
    pub(super) fn by_session(self) -> Option<SessionId> {
        match self {
            Attempt::First { session } => Some(session),
            Attempt::Retry => None,
        }
    }
}

/// Reviewed work to merge into the target branch, and what to do with its item afterwards.
#[derive(Clone)]
pub(super) struct MergeRequest {
    pub(super) item: ItemId,
    /// The reviewed commit.
    pub(super) commit: CommitId,
    /// The comment that says why, for that move.
    pub(super) because: Option<CommentId>,
    pub(super) attempt: Attempt,
}

/// An item whose approved work is on its way to the target branch, and where it is on the way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProgress {
    pub item: ItemId,
    pub step: MergeStep,
}

/// Where approved work is on its way to the target branch, as the merge task of this machine has
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStep {
    /// Waits for its turn: `behind` is the item merged or queued just before it, none when it is
    /// next and the merge task has not taken it yet.
    Queued { behind: Option<ItemId> },
    /// The merge task has taken it: it makes, claims or writes the merge, around its checks.
    Merging,
    /// Its checks wait for the check worktree, which the checks of a submission hold, since
    /// `since_ms` (milliseconds since the Unix epoch).
    AwaitingChecks { since_ms: u64 },
    /// The check `check`, number `number` of `of` in the policy, runs on the merge since `since_ms`.
    Checking {
        check: CommandName,
        number: usize,
        of: usize,
        since_ms: u64,
    },
    /// The check `check`, which failed on the merge, runs on the target's own tree since
    /// `since_ms`, to tell whether the failure is the work's fault.
    CheckingTarget { check: CommandName, since_ms: u64 },
}

/// The merges of one workforce that wait for its merge task, which makes them one after the
/// other, so that a slow merge holds up only the merges behind it.
#[derive(Default)]
pub(crate) struct MergeQueue {
    queued: Mutex<Queued>,
    added: Notify,
}

#[derive(Default)]
struct Queued {
    /// The merge the merge task makes now, and its step.
    current: Option<(ItemId, MergeStep)>,
    /// At most one request per item, in the order they came.
    requests: VecDeque<MergeRequest>,
    /// The items whose session is ending and will queue the first attempt: no retry of them is
    /// queued meanwhile.
    reserved: BTreeSet<ItemId>,
}

/// The first attempt at merging the work of a session that is ending, kept from the queue until
/// the session has ended. Until then no retry of the item is queued; dropped, it lets them in.
#[must_use]
pub(super) struct Reservation<'queue> {
    queue: &'queue MergeQueue,
    request: MergeRequest,
}

impl Reservation<'_> {
    pub(super) fn queue(self) {
        self.queue.push(self.request.clone());
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.queue.lock().reserved.remove(&self.request.item);
    }
}

impl MergeQueue {
    /// Holds the first attempt of a session that is ending until [`Reservation::queue`], and
    /// keeps retries of its item out until then, so that the move to `done` is the session's.
    pub(super) fn reserve(&self, request: MergeRequest) -> Reservation<'_> {
        let mut queued = self.lock();
        queued.reserved.insert(request.item);
        queued.requests.retain(|queued| queued.item != request.item);
        drop(queued);
        Reservation {
            queue: self,
            request,
        }
    }

    /// Queues a merge, unless one of the item is queued already or reserved for a first attempt.
    /// A first attempt takes the place of a queued retry, so that the session that did the work
    /// still hears of it.
    pub(super) fn push(&self, request: MergeRequest) {
        let mut queued = self.lock();
        if request.attempt == Attempt::Retry && queued.reserved.contains(&request.item) {
            return;
        }
        match queued
            .requests
            .iter_mut()
            .find(|queued| queued.item == request.item)
        {
            Some(queued) => {
                if let Attempt::First { .. } = request.attempt {
                    *queued = request;
                }
            }
            None => queued.requests.push_back(request),
        }
        drop(queued);
        self.added.notify_one();
    }

    /// The next merge to make, once there is one, which is the current one from then on.
    async fn next(&self) -> MergeRequest {
        loop {
            {
                let mut queued = self.lock();
                let next = queued.requests.pop_front();
                queued.current = next
                    .as_ref()
                    .map(|request| (request.item, MergeStep::Merging));
                if let Some(request) = next {
                    return request;
                }
            }
            self.added.notified().await;
        }
    }

    /// Says that the current merge, of `item`, is at `step` now.
    pub(super) fn step(&self, item: ItemId, step: MergeStep) {
        if let Some((current, at)) = &mut self.lock().current
            && *current == item
        {
            *at = step;
        }
    }

    /// The merge being made and the merges that wait, in the order they are made.
    pub(crate) fn progress(&self) -> Vec<MergeProgress> {
        let queued = self.lock();
        let mut progress: Vec<MergeProgress> = queued
            .current
            .iter()
            .map(|(item, step)| MergeProgress {
                item: *item,
                step: step.clone(),
            })
            .collect();
        let mut behind = queued.current.as_ref().map(|(item, _)| *item);
        for request in &queued.requests {
            progress.push(MergeProgress {
                item: request.item,
                step: MergeStep::Queued { behind },
            });
            behind = Some(request.item);
        }
        progress
    }

    /// Makes the queued merges with `merge`, one at a time, until `stop` completes. A merge that
    /// has begun is finished first.
    async fn run<F: Future<Output = ()>>(
        &self,
        stop: impl Future<Output = ()>,
        mut merge: impl FnMut(MergeRequest) -> F,
    ) {
        let mut stop = std::pin::pin!(stop);
        loop {
            let request = tokio::select! {
                request = self.next() => request,
                () = &mut stop => return,
            };
            merge(request).await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Queued> {
        self.queued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Makes the merges of a workforce for as long as the daemon runs and the storage of the
/// workforce does.
pub(crate) async fn run_merger(daemon: Weak<Daemon>, workforce: WorkforceId, loaded: Arc<Loaded>) {
    let Some(mut halted) = daemon.upgrade().map(|strong| strong.halted.subscribe()) else {
        return;
    };
    let mut heads = loaded.storage.watch_heads();
    let stop = async {
        tokio::select! {
            _ = halted.wait_for(|halted| *halted) => {}
            () = async { while heads.changed().await.is_ok() {} } => {}
        }
    };
    let (daemon, loaded) = (&daemon, &loaded);
    let merge = move |request: MergeRequest| async move {
        let item = request.item;
        let Some(daemon) = daemon.upgrade() else {
            return;
        };
        if let Err(error) = daemon.merge_item(workforce, loaded, request).await {
            tracing::warn!(
                "could not merge #{}: {}",
                item.short(),
                wf_core::error_chain(&error)
            );
        }
    };
    loaded.merges.run(stop, merge).await;
}

impl Daemon {
    /// Merges reviewed work into the target branch and finishes the item. What cannot be merged
    /// now leaves the item where the principal or a later session will see it.
    pub(super) async fn merge_item(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        request: MergeRequest,
    ) -> Result<(), SessionError> {
        let MergeRequest {
            item,
            commit,
            because,
            attempt,
        } = request;
        let state = self.snapshot(loaded).await?;
        let ItemEntry::Live(live) = state.item(item).ok_or(SessionError::UnknownItem(item))? else {
            return Err(SessionError::Archived(item));
        };
        let policy = &state.policy().ok_or(SessionError::NoPolicy)?.policy;
        let plan = MergePlan::of(live, commit);
        if plan == MergePlan::Nothing {
            return Ok(());
        }
        // Queued while an earlier merge of the item ran, which sent it back to work or left it
        // waiting on the principal, as failed checks do.
        let pending = PendingMerge { item, commit };
        if attempt == Attempt::Retry && !state.pending_merges().contains(&pending) {
            return Ok(());
        }
        // The submission's checks, or anyone, left a blocker for the principal: it waits for them.
        if live.has_open_blocker() {
            return Ok(());
        }
        let principal = self.principal_of_device(&state)?;
        if plan == MergePlan::MoveToDone {
            self.move_item(
                loaded,
                principal,
                item,
                ItemState::Done,
                because,
                attempt.by_session(),
            )
            .await?;
            return Ok(());
        }
        self.ensure_bare_repository(workforce, &loaded.storage)
            .await;
        let target = policy.merge.target.clone();
        let comment = |body: String| {
            self.author(
                loaded,
                Actor::Daemon(principal),
                EventBody::Commented(Commented::plain(item, body)),
            )
        };
        // What cannot start claims nothing: a claim would say a merge is under way, and hold up
        // the devices that could make it.
        match self.follow_target(workforce, loaded).await? {
            TargetAt::Tip { .. } => {}
            TargetAt::Elsewhere => return Ok(()),
            TargetAt::Unrelated { branch, tip } => {
                if attempt != Attempt::Retry {
                    comment(format!(
                        "Waiting to merge: {target} is at {}, which has no history in common with \
                         {}, the tip the log names. `wf inbox` says what to do.",
                        branch.short(),
                        tip.short()
                    ))
                    .await?;
                }
                return Ok(());
            }
        }
        // Another device that is there holds the merge: it makes it.
        if !self
            .hold_merge(workforce, loaded, principal, item, commit, Claiming::Claim)
            .await?
        {
            return Ok(());
        }
        let checks = match &policy.merge.mode {
            MergeMode::Local => policy.merge.checks.clone(),
            // The origin decides the merge, and this daemon cannot ask it yet. The work waits in
            // `review`; the open blocker keeps the next attempts from writing another.
            MergeMode::Origin { .. } => {
                let text = format!(
                    "Approved, but this daemon cannot merge with `[merge] mode = \"origin\"` yet, \
                     so the work waits in review. To merge it into {target} here instead, set \
                     `mode = \"local\"` with `wf policy edit` and resolve this."
                );
                self.comment_to_principal(
                    loaded,
                    &state,
                    principal,
                    item,
                    CommentKind::Blocker,
                    text,
                )
                .await?;
                return Ok(());
            }
        };
        let message = format!("Merge #{}: {}", HashId::short(&item), live.title());
        let chain = state.chain_commits();
        let open = state.after_failed_merge(item, MergeFailure::Conflict);

        // A merge that cannot be made leaves the item in `review`, where the session that did the
        // work moved it and the dispatcher tries again.
        let cannot_merge = |why: String| {
            let note = format!("Could not merge into {target}: {why}. The daemon tries again.");
            let comment = &comment;
            async move {
                if attempt != Attempt::Retry {
                    comment(note).await?;
                }
                Ok::<_, SessionError>(())
            }
        };
        let repository = self.bare_repository(workforce);
        let signing = match self.merge_signing() {
            Ok(signing) => signing,
            Err(error) => return cannot_merge(wf_core::error_chain(&error)).await,
        };
        // Held through the checks, the snapshot would cost a copy of the state when an event comes.
        drop(state);
        let mut outcome = MergeOutcome::TargetMoved;
        // The tip the merge moved the target from; none for work found landed already.
        let mut onto = None;
        // Held from moving the target until the merge is written, so it is not taken for a push.
        let mut moving = None;
        for _ in 0..MERGE_ATTEMPTS {
            loaded.merges.step(item, MergeStep::Merging);
            onto = None;
            moving = None;
            // A merge starts only on the tip the log names, or a fork would be made on purpose.
            let TargetAt::Tip { at } = self.follow_target(workforce, loaded).await? else {
                return Ok(());
            };
            #[cfg(test)]
            if let Some(hook) = self.before_merge_tree.lock().unwrap().take() {
                hook();
            }
            let made = {
                let (repository, target, chain) =
                    (repository.clone(), target.clone(), chain.clone());
                blocking(move || GitCli::open(&repository)?.merge_tree(&target, commit, &chain))
                    .await
                    .and_then(|made| made.map_err(SessionError::from))
            };
            let made = match made {
                Ok(made) => made,
                Err(error) => {
                    cannot_merge(wf_core::error_chain(&error)).await?;
                    return Err(error);
                }
            };
            outcome = match made {
                MergeTree::Landed { commit } => MergeOutcome::Merged { commit },
                MergeTree::Conflict { paths } => MergeOutcome::Conflict { paths },
                MergeTree::Rewritten => {
                    let written = comment(format!(
                        "{} is on a history of {target} that was rewritten since the work began: \
                         it cannot be merged, as the old history would come back with it. The \
                         next session takes its own commits across, with `git rebase --onto {at} \
                         <the commit before its first>`.",
                        commit.short()
                    ))
                    .await?;
                    if let Some(open) = open {
                        let because = Some(CommentId::from(written.id()));
                        self.move_item(
                            loaded,
                            principal,
                            item,
                            open,
                            because,
                            attempt.by_session(),
                        )
                        .await?;
                    }
                    return Ok(());
                }
                // A push came since the pass, which the next one writes down first: merged onto
                // it now, the merge would start from a commit no move made, and lose.
                MergeTree::Clean { base, .. } if base != at => MergeOutcome::TargetMoved,
                MergeTree::Clean { base, tree } => {
                    onto = Some(base);
                    let failed = match self
                        .check_merge(
                            workforce,
                            &repository,
                            &checks,
                            base,
                            tree,
                            CheckStage::Merge,
                            |step| loaded.merges.step(item, step),
                        )
                        .await
                    {
                        Ok(failed) => failed,
                        Err(error) => {
                            cannot_merge(wf_core::error_chain(&error)).await?;
                            return Err(error);
                        }
                    };
                    if !failed.is_empty() {
                        self.checks_failed(loaded, principal, item, attempt, &target, failed)
                            .await?;
                        return Ok(());
                    }
                    // Another device's claim, which came while the checks ran, holds it now.
                    if !self
                        .hold_merge(workforce, loaded, principal, item, commit, Claiming::Keep)
                        .await?
                    {
                        return Ok(());
                    }
                    loaded.merges.step(item, MergeStep::Merging);
                    moving = Some(loaded.target.seen.lock().await);
                    let (repository, target, message, signing) = (
                        repository.clone(),
                        target.clone(),
                        message.clone(),
                        signing.clone(),
                    );
                    let merged = blocking(move || {
                        GitCli::open(&repository)?
                            .commit_merge(&target, base, tree, commit, &message, &signing)
                    })
                    .await
                    .and_then(|merged| merged.map_err(SessionError::from));
                    match merged {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            cannot_merge(wf_core::error_chain(&error)).await?;
                            return Err(error);
                        }
                    }
                }
            };
            // The target moved while it was checked or merged: the new merge is checked again.
            if outcome != MergeOutcome::TargetMoved {
                break;
            }
        }
        match outcome {
            MergeOutcome::Merged { commit: merged } => {
                self.author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Merged(Merged {
                        item,
                        reviewed: commit,
                        commit: merged,
                        onto,
                    }),
                )
                .await?;
                if let Some(mut seen) = moving.take() {
                    *seen = Some(merged);
                }
                // The refs pass removes its branch and repository: a merged item is finished.
                self.move_item(
                    loaded,
                    principal,
                    item,
                    ItemState::Done,
                    because,
                    attempt.by_session(),
                )
                .await?;
            }
            MergeOutcome::Conflict { paths } => {
                let written = comment(format!(
                    "Merging into {target} conflicts in {}. The next session resolves it: its submission rebases the branch onto {target}.",
                    paths.join(", ")
                ))
                .await?;
                if let Some(open) = open {
                    let because = Some(CommentId::from(written.id()));
                    self.move_item(loaded, principal, item, open, because, attempt.by_session())
                        .await?;
                }
            }
            MergeOutcome::TargetMoved if attempt == Attempt::Retry => {}
            MergeOutcome::TargetMoved => {
                comment(format!("Waiting to merge: {target} kept moving.")).await?;
            }
        }
        Ok(())
    }
}

/// Whether a device that holds no claim on a merge claims it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Claiming {
    Claim,
    /// Only asks whether its claim still holds.
    Keep,
}

impl Daemon {
    /// Whether this device holds the merge of the reviewed `commit` of `item`: its claim is the
    /// earliest of a device that is there. With `Claiming::Claim` it claims a merge nobody holds,
    /// if it meets `[merge] requires` and has the commit, and holds it once it has heard from the
    /// devices that could have claimed it too.
    pub(super) async fn hold_merge(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        principal: PrincipalKey,
        item: ItemId,
        commit: CommitId,
        claiming: Claiming,
    ) -> Result<bool, SessionError> {
        let own = self.device();
        let held_here = |holder: Option<DeviceKey>| {
            if let Some(device) = holder.filter(|device| *device != own) {
                tracing::info!(
                    "#{}: device {} holds the merge, so it merges",
                    item.short(),
                    device.fmt_short()
                );
            }
            holder == Some(own)
        };
        let (holder, may_merge) = self.merge_holder(loaded, item, commit).await?;
        match (holder, claiming) {
            (Some(_), Claiming::Claim | Claiming::Keep) => Ok(held_here(holder)),
            (None, Claiming::Keep) => Ok(false),
            // Its hardware does not meet `[merge] requires`: a device that does merges it.
            (None, Claiming::Claim) if !may_merge => Ok(false),
            (None, Claiming::Claim) => {
                // Without it, its claim would hold up the devices that could merge it now.
                let repository = self.bare_repository(workforce);
                let here =
                    blocking(move || GitCli::open(&repository)?.has_commit(commit)).await??;
                if !here {
                    return Ok(false);
                }
                self.author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::MergeClaimed(MergeClaimed { item, commit }),
                )
                .await?;
                // Another device that is there may have claimed it just now, earlier, and not be
                // heard from yet: a sync with each brings its claim, or gives it this one before
                // it claims.
                self.sync_with_merging_devices(workforce, loaded).await;
                let (holder, _) = self.merge_holder(loaded, item, commit).await?;
                Ok(held_here(holder))
            }
        }
    }

    /// The device whose claim holds the merge of `commit` of `item` now, and whether this device
    /// may merge at all.
    async fn merge_holder(
        &self,
        loaded: &Loaded,
        item: ItemId,
        commit: CommitId,
    ) -> Result<(Option<DeviceKey>, bool), SessionError> {
        let (own, presence, now_ms) = (self.device(), self.presence_now(), wf_store::now_ms());
        Ok(self
            .read(loaded, move |state| {
                let holder = state
                    .merge_holder(item, commit, own, &presence, now_ms)
                    .map(|claim| claim.device);
                (holder, state.may_merge(own))
            })
            .await?)
    }

    /// Syncs twice with the other devices that are there and may merge, for [`CLAIM_SETTLE`] at
    /// most. A claim another device wrote while the first sync ran, before it had this one, is
    /// with it once the first has ended, so the second brings it.
    async fn sync_with_merging_devices(&self, workforce: WorkforceId, loaded: &Loaded) {
        let (own, presence, now_ms) = (self.device(), self.presence_now(), wf_store::now_ms());
        let Ok(devices) = self
            .read(loaded, move |state| {
                let lease = state.lease();
                peers_of(state, own)
                    .into_iter()
                    .filter(|device| state.may_merge(*device))
                    .filter(|device| !presence.gone(*device, lease, now_ms))
                    .map(|device| (device, device.fmt_short()))
                    .collect::<Vec<_>>()
            })
            .await
        else {
            return;
        };
        if devices.is_empty() {
            return;
        }
        let Ok(node) = self.node().await else {
            return;
        };
        let synced = async {
            for _ in 0..2 {
                sync_all(&node, workforce, devices.clone(), Some(self.presence())).await;
            }
        };
        let _ = tokio::time::timeout(CLAIM_SETTLE, synced).await;
    }

    /// How the merge commit is signed, as the machine config says now.
    fn merge_signing(&self) -> Result<CommitSigning, SessionError> {
        Ok(match self.machine_config()?.commits.merge_signing {
            MergeSigningConfig::AsConfigured => CommitSigning::AsConfigured,
            MergeSigningConfig::Unsigned => CommitSigning::Unsigned,
            MergeSigningConfig::Device => CommitSigning::Key(self.device_signing_key()?),
        })
    }

    /// The device's key as an SSH key file that `ssh-keygen` signs merges with, written beside the
    /// device key, readable only by its owner.
    fn device_signing_key(&self) -> Result<PathBuf, SessionError> {
        let path = self.launch.data_dir.device_ssh_key();
        let text = wf_vcs::signing::device_private_key(&self.device)?;
        if std::fs::read_to_string(&path).ok().as_deref() == Some(text.as_str()) {
            return Ok(path);
        }
        crate::data_dir::write_private(&path, text.as_bytes()).map_err(|source| {
            SessionError::Io {
                path: path.clone(),
                source,
            }
        })?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::{Notify, mpsc};
    use wf_core::id::{ItemId, SessionId};
    use wf_core::session::CommitId;

    use super::{Attempt, MergeProgress, MergeQueue, MergeRequest, MergeStep};

    fn request(seed: u8, attempt: Attempt) -> MergeRequest {
        MergeRequest {
            item: ItemId::from_bytes([seed; 32]),
            commit: CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap()),
            because: None,
            attempt,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_merge_holds_up_only_the_merges_behind_it() {
        let queue = Arc::new(MergeQueue::default());
        let release = Arc::new(Notify::new());
        let (started, mut starts) = mpsc::unbounded_channel();
        let merger = tokio::spawn({
            let (queue, release) = (Arc::clone(&queue), Arc::clone(&release));
            async move {
                queue
                    .run(std::future::pending(), |request| {
                        let (release, started) = (Arc::clone(&release), started.clone());
                        async move {
                            started.send(request.item).unwrap();
                            release.notified().await;
                        }
                    })
                    .await;
            }
        });

        queue.push(request(1, Attempt::Retry));
        assert_eq!(starts.recv().await, Some(ItemId::from_bytes([1; 32])));
        // The dispatcher only queues: it goes on while the first merge has not ended.
        queue.push(request(2, Attempt::Retry));
        queue.push(request(2, Attempt::Retry));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(starts.try_recv().is_err(), "the second waits for the first");

        release.notify_one();
        assert_eq!(starts.recv().await, Some(ItemId::from_bytes([2; 32])));
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(starts.try_recv().is_err(), "an item is queued once");
        merger.abort();
    }

    #[tokio::test]
    async fn two_items_ready_at_once_are_merged_one_after_the_other() {
        let queue = MergeQueue::default();
        queue.push(request(1, Attempt::Retry));
        queue.push(request(2, Attempt::Retry));
        let running = AtomicUsize::new(0);
        let merged = std::sync::Mutex::new(Vec::new());
        let done = Notify::new();
        queue
            .run(done.notified(), |request| {
                let (running, merged, done) = (&running, &merged, &done);
                async move {
                    assert_eq!(running.fetch_add(1, Ordering::SeqCst), 0, "one at a time");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                    let mut merged = merged.lock().unwrap();
                    merged.push(request.item);
                    if merged.len() == 2 {
                        done.notify_one();
                    }
                }
            })
            .await;
        assert_eq!(
            merged.into_inner().unwrap(),
            [ItemId::from_bytes([1; 32]), ItemId::from_bytes([2; 32])]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_queue_says_which_merge_runs_which_check_and_what_waits_behind_it() {
        let queue = Arc::new(MergeQueue::default());
        let (first, second) = (ItemId::from_bytes([1; 32]), ItemId::from_bytes([2; 32]));
        queue.push(request(1, Attempt::Retry));
        queue.push(request(2, Attempt::Retry));
        assert_eq!(
            queue.progress(),
            [
                MergeProgress {
                    item: first,
                    step: MergeStep::Queued { behind: None },
                },
                MergeProgress {
                    item: second,
                    step: MergeStep::Queued {
                        behind: Some(first),
                    },
                },
            ]
        );

        let release = Arc::new(Notify::new());
        let (checking, mut checks) = mpsc::unbounded_channel();
        let merger = tokio::spawn({
            let (queue, release) = (Arc::clone(&queue), Arc::clone(&release));
            async move {
                let steps = Arc::clone(&queue);
                queue
                    .run(std::future::pending(), |request| {
                        let (release, checking, steps) =
                            (Arc::clone(&release), checking.clone(), Arc::clone(&steps));
                        async move {
                            steps.step(
                                request.item,
                                MergeStep::Checking {
                                    check: wf_core::name::CommandName::new("test").unwrap(),
                                    number: 2,
                                    of: 4,
                                    since_ms: 5_000,
                                },
                            );
                            checking.send(request.item).unwrap();
                            release.notified().await;
                        }
                    })
                    .await;
            }
        });
        assert_eq!(checks.recv().await, Some(first));
        assert_eq!(
            queue.progress(),
            [
                MergeProgress {
                    item: first,
                    step: MergeStep::Checking {
                        check: wf_core::name::CommandName::new("test").unwrap(),
                        number: 2,
                        of: 4,
                        since_ms: 5_000,
                    },
                },
                MergeProgress {
                    item: second,
                    step: MergeStep::Queued {
                        behind: Some(first),
                    },
                },
            ]
        );
        // A step said of a merge that is not the current one changes nothing.
        queue.step(second, MergeStep::Merging);
        assert_eq!(
            queue.progress()[1].step,
            MergeStep::Queued {
                behind: Some(first)
            }
        );

        release.notify_one();
        assert_eq!(checks.recv().await, Some(second));
        assert_eq!(queue.progress().len(), 1, "the first is merged");
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(queue.progress(), [], "nothing is in the merge");
        merger.abort();
    }

    #[test]
    fn the_first_attempt_takes_the_place_of_a_queued_retry() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        queue.push(request(1, Attempt::Retry));
        queue.push(request(1, Attempt::First { session }));
        queue.push(request(1, Attempt::Retry));
        let requests = &queue.lock().requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].attempt, Attempt::First { session });
    }

    #[test]
    fn no_retry_is_queued_while_a_session_holds_its_first_attempt() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        let first_attempt = queue.reserve(request(1, Attempt::First { session }));
        queue.push(request(1, Attempt::Retry));
        assert!(queue.lock().requests.is_empty(), "the retry waits");
        first_attempt.queue();
        queue.push(request(1, Attempt::Retry));
        let requests = &queue.lock().requests;
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].attempt, Attempt::First { session });
    }

    #[test]
    fn a_dropped_reservation_lets_retries_in() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        drop(queue.reserve(request(1, Attempt::First { session })));
        queue.push(request(1, Attempt::Retry));
        assert_eq!(queue.lock().requests.len(), 1);
    }
}
