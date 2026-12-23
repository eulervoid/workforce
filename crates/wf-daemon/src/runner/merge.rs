//! Merging reviewed work into the target branch of its item.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use wf_core::event::{CheckStage, Commented, EventBody, MergeClaimed, Merged};
use wf_core::id::{CommentId, EventId, HashId, SessionId, TaskId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey, PrincipalKey};
use wf_core::item::{TaskEntry, TaskState};
use wf_core::lifecycle::{MergeFailure, MergePlan, OriginWait};
use wf_core::name::CommandName;
use wf_core::policy::{AttributionConfig, LandingConfig, MergeMode};
use wf_core::review::PendingMerge;
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_vcs::{CommitSigning, GitCli, Landing, MergeOutcome, MergeTree, SquashAuthor, item_branch};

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
    /// Queued by the dispatcher for work that waits to be merged.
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
    pub(super) item: TaskId,
    /// The reviewed commit.
    pub(super) commit: CommitId,
    /// The comment that says why, for that move.
    pub(super) because: Option<CommentId>,
    pub(super) attempt: Attempt,
}

/// An item whose approved work is on its way to the target branch, and where it is on the way.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeProgress {
    pub item: TaskId,
    pub step: MergeStep,
}

/// Where approved work is on its way to the target branch, as the merge task of this machine has
/// it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeStep {
    /// Waits for its turn: `behind` is the item merged or queued just before it, none when it is
    /// next and the merge task has not taken it yet.
    Queued { behind: Option<TaskId> },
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
    /// In merge mode `origin`: its pull request `url` is open at the origin, which merges it, and
    /// waits for `waits_for`; `auto_merge` says whether it merges by itself once nothing holds it.
    AtOrigin {
        url: String,
        waits_for: OriginWait,
        auto_merge: AutoMerge,
    },
}

impl MergeStep {
    /// Whether the merge task of this machine makes the merge or has it queued, rather than the
    /// origin.
    pub(crate) fn is_in_merge_task(&self) -> bool {
        match self {
            MergeStep::Queued { .. }
            | MergeStep::Merging
            | MergeStep::AwaitingChecks { .. }
            | MergeStep::Checking { .. }
            | MergeStep::CheckingTarget { .. } => true,
            MergeStep::AtOrigin { .. } => false,
        }
    }
}

/// Whether the origin merges an open pull request by itself once nothing holds it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoMerge {
    /// Auto-merge is on at the origin.
    On,
    /// It is off: the policy does not ask for it, or turning it on has yet to go through.
    Off,
    /// The policy asks for it, and the origin refused to turn it on, as `why` says: as when the
    /// repository does not allow auto-merge. It is asked again on each pass.
    Refused { why: String },
}

/// The merges of one workforce that wait for its merge task, which makes them one after the
/// other, so that a slow merge holds up only the merges behind it.
#[derive(Default)]
pub(crate) struct MergeQueue {
    queued: Mutex<Queued>,
    added: Notify,
    /// A merge could not be made: the dispatcher learns when to try it again.
    failed: Notify,
}

#[derive(Default)]
struct Queued {
    /// The merge the merge task makes now, and its step.
    current: Option<(TaskId, MergeStep)>,
    /// At most one request per item, in the order they came.
    requests: VecDeque<MergeRequest>,
    /// The items whose session is ending and will queue the first attempt: no retry of them is
    /// queued meanwhile.
    reserved: BTreeSet<TaskId>,
    /// What was said on each item about merging the commit, so that each is said once however
    /// often the merge is tried.
    told: BTreeMap<TaskId, (CommitId, BTreeSet<String>)>,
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

    /// Queues a retry the principal asked for, unless a merge of the item is being made: that one
    /// is the try they asked for.
    fn push_unless_current(&self, request: MergeRequest) {
        let is_current = self
            .lock()
            .current
            .as_ref()
            .is_some_and(|(item, _)| *item == request.item);
        if !is_current {
            self.push(request);
        }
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

    /// Whether `note` about merging `commit` of `item` is new: not said yet of that commit.
    /// Remembers it as said.
    fn first_telling(&self, item: TaskId, commit: CommitId, note: &str) -> bool {
        let mut queued = self.lock();
        let (told_of, notes) = queued
            .told
            .entry(item)
            .or_insert_with(|| (commit, BTreeSet::new()));
        if *told_of != commit {
            *told_of = commit;
            notes.clear();
        }
        notes.insert(note.to_string())
    }

    /// Once a merge could not be made since the last call.
    pub(super) async fn failed(&self) {
        self.failed.notified().await;
    }

    /// Forgets what was said about merging `item`: it merged.
    fn forget_told(&self, item: TaskId) {
        self.lock().told.remove(&item);
    }

    /// Says that the current merge, of `item`, is at `step` now.
    pub(super) fn step(&self, item: TaskId, step: MergeStep) {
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
                crate::explain(&error)
            );
        }
    };
    loaded.merges.run(stop, merge).await;
}

impl Daemon {
    /// Tries to merge the approved work of `item`, which this device could not merge, now instead
    /// of when its wait is over. A merge of it that is queued or being made already is not joined
    /// by a second one.
    pub(crate) fn retry_merge_now(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        item: TaskId,
    ) -> Result<(), SessionError> {
        let commit = self
            .faults
            .retry_merge_now(workforce, item)
            .ok_or(SessionError::NoFailedMerge(item))?;
        loaded.merges.push_unless_current(MergeRequest {
            item,
            commit,
            because: None,
            attempt: Attempt::Retry,
        });
        // In merge mode `origin` the merge task leaves the work to the follower of the pull
        // requests; without work at the origin, that has nothing to ask.
        loaded.ask_forge.notify_one();
        Ok(())
    }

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
        let TaskEntry::Live(live) = state.task(item).ok_or(SessionError::UnknownItem(item))? else {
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
        // Queued before an earlier attempt failed: it waits for its time, as the dispatcher does.
        if attempt == Attempt::Retry
            && self
                .faults
                .merge_retry_ms(workforce, item, commit)
                .is_some_and(|retry_ms| retry_ms > wf_store::now_ms())
        {
            return Ok(());
        }
        // The submission's checks, or anyone, left a blocker for the principal: it waits for them.
        if live.item().has_open_blocker() {
            return Ok(());
        }
        let principal = self.principal_of_device(&state)?;
        if plan == MergePlan::MoveToDone {
            self.move_item(
                loaded,
                principal,
                item,
                TaskState::Done,
                because,
                attempt.by_session(),
            )
            .await?;
            return Ok(());
        }
        match policy.merge.mode {
            MergeMode::Local => {}
            // The origin decides the merge: the follower of its pull requests claims the work,
            // opens one and finishes the item once it merged.
            MergeMode::Origin { .. } => return Ok(()),
        }
        self.ensure_bare_repository(workforce, &loaded.storage)
            .await;
        let target_branch = state.target_of(live).ok_or(SessionError::NoPolicy)?.clone();
        let target = target_branch.to_string();
        let comment = |body: String| {
            self.author(
                loaded,
                Actor::Daemon(principal),
                EventBody::Commented(Commented::plain(item.into(), body)),
            )
        };
        // Said once for the item, the commit and what it says, whatever the attempt: a merge
        // that is tried again until it works would say it each time.
        let tell = |note: String| {
            let comment = &comment;
            async move {
                if loaded.merges.first_telling(item, commit, &note) {
                    comment(note).await?;
                }
                Ok::<_, SessionError>(())
            }
        };
        // Its checks would fail for the full disk. The dispatcher queues it again once there is space.
        if self.faults.blocking_all().is_some() {
            return Ok(());
        }
        // What cannot start claims nothing: a claim would say a merge is under way, and hold up
        // the devices that could make it.
        match self
            .follow_target(workforce, loaded, &target_branch)
            .await?
        {
            TargetAt::Tip { .. } => {}
            TargetAt::Elsewhere | TargetAt::Awaited => return Ok(()),
            TargetAt::Missing => {
                tell(format!(
                    "Waiting to merge: there is no branch {target}. `wf inbox` says what to do."
                ))
                .await?;
                return Ok(());
            }
            TargetAt::Unrelated { branch, tip } => {
                tell(format!(
                    "Waiting to merge: {target} is at {}, which has no history in common with {}, \
                     the tip the log names. `wf inbox` says what to do.",
                    branch.short(),
                    tip.short()
                ))
                .await?;
                return Ok(());
            }
        }
        // A merge that cannot be made leaves the item in `review`, where the session that did the
        // work moved it, and waits on the principal; the dispatcher tries it again, later each
        // time.
        let cannot_merge = |why: String| {
            let note = format!(
                "Could not merge {} into {target}: {why}. The daemon tries again, and `wf inbox` \
                 lists it until it merges.",
                commit.short()
            );
            self.faults.note_cannot_merge(
                workforce,
                item,
                commit,
                why,
                self.launch.intervals.retry_merge,
            );
            loaded.merges.failed.notify_one();
            tell(note)
        };
        if policy.commits.attribution == AttributionConfig::Principal
            && self.machine_config()?.commits.merge_signing == MergeSigningConfig::Device
        {
            let (holder, may_merge) = self.merge_holder(loaded, item, commit).await?;
            // Only the device that would merge says so.
            if !may_merge || holder.is_some_and(|holder| holder != self.device()) {
                return Ok(());
            }
            return cannot_merge(crate::explain(&SessionError::DeviceSignsForPrincipal)).await;
        }
        // Another device that is there holds the merge: it makes it.
        if !self
            .hold_merge(workforce, loaded, principal, item, commit, Claiming::Claim)
            .await?
        {
            return Ok(());
        }
        let checks = policy.merge.checks.clone();
        let landing = self.landing(loaded, &state, item).await?;
        let chain = state.chain_commits(&target_branch);
        let open = state.after_failed_merge(item, MergeFailure::Conflict);
        let repository = self.bare_repository(workforce);
        let signing = match self.merge_signing() {
            Ok(signing) => signing,
            Err(error) => return cannot_merge(crate::explain(&error)).await,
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
            let TargetAt::Tip { at } = self
                .follow_target(workforce, loaded, &target_branch)
                .await?
            else {
                return Ok(());
            };
            #[cfg(test)]
            if let Some(hook) = self.before_merge_tree.lock().unwrap().take() {
                hook();
            }
            let made = {
                let (repository, target, chain, landing, signing) = (
                    repository.clone(),
                    target.clone(),
                    chain.clone(),
                    landing.clone(),
                    signing.clone(),
                );
                let worktree = self.launch.data_dir.replay_worktree(&workforce);
                blocking(move || {
                    GitCli::open(&repository)?
                        .landing_tree(&target, commit, &chain, &landing, &signing, &worktree)
                })
                .await
                .and_then(|made| made.map_err(SessionError::from))
            };
            let made = match made {
                Ok(made) => made,
                Err(error) => {
                    cannot_merge(crate::explain(&error)).await?;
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
                MergeTree::Clean { base, tree, head } => {
                    onto = Some(base);
                    let failed = match self
                        .check_merge(
                            workforce,
                            loaded,
                            item,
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
                            self.faults.note_space("what a check needs", &error);
                            cannot_merge(crate::explain(&error)).await?;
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
                    moving = Some(loaded.targets.seen.lock().await);
                    let (repository, target, landing, signing) = (
                        repository.clone(),
                        target.clone(),
                        landing.clone(),
                        signing.clone(),
                    );
                    let merged = blocking(move || {
                        GitCli::open(&repository)?
                            .land(&target, base, tree, head, commit, &landing, &signing)
                    })
                    .await
                    .and_then(|merged| merged.map_err(SessionError::from));
                    match merged {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            cannot_merge(crate::explain(&error)).await?;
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
                        task: item,
                        reviewed: commit,
                        commit: merged,
                        target: target_branch.clone(),
                        onto,
                    }),
                )
                .await?;
                if let Some(mut seen) = moving.take() {
                    seen.insert(target_branch, merged);
                }
                self.faults.merged(workforce, item);
                loaded.merges.forget_told(item);
                let repository = repository.clone();
                let forgotten =
                    blocking(move || GitCli::open(&repository)?.forget_landing(commit)).await;
                if let Err(error) = forgotten.and_then(|forgotten| Ok(forgotten?)) {
                    // Nothing reads it any more.
                    tracing::warn!(
                        "could not remove the ref of what #{} landed as: {}",
                        item.short(),
                        crate::explain(&error)
                    );
                }
                // The refs pass removes its branch and repository: a merged item is finished.
                self.move_item(
                    loaded,
                    principal,
                    item,
                    TaskState::Done,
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
            MergeOutcome::TargetMoved => {
                tell(format!("Waiting to merge: {target} kept moving.")).await?;
            }
        }
        Ok(())
    }
}

impl Daemon {
    /// How the work of `item` goes onto its target, and with which message, as the policy says.
    pub(super) async fn landing(
        &self,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
    ) -> Result<Landing, SessionError> {
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            return Err(SessionError::UnknownItem(item));
        };
        let config = state.history_config();
        let branch = item_branch(item);
        Ok(match config.landing {
            LandingConfig::Merge => Landing::Merge {
                message: state.merge_message(live, &branch),
            },
            LandingConfig::Commits => Landing::Commits,
            LandingConfig::Squash => Landing::Squash {
                message: self.squash_message(loaded, state, item).await?,
                author: match config.attribution {
                    AttributionConfig::Agent => SquashAuthor::OfTheWork,
                    AttributionConfig::Principal => SquashAuthor::AsConfigured,
                },
            },
        })
    }

    /// The message the agent gave with the latest submission of `item`, as it wrote it.
    pub(super) async fn submitted_message(
        &self,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
    ) -> Result<Option<String>, SessionError> {
        let Some(comment) = state.commit_message_comment(item) else {
            return Ok(None);
        };
        let written = loaded
            .storage
            .with(move |replica| {
                wf_store::EventStore::event(replica.store(), &EventId::from(comment))
            })
            .await??;
        Ok(written.and_then(|event| {
            let EventBody::Commented(commented) = event.content.body else {
                return None;
            };
            Some(commented.text)
        }))
    }

    /// The message of the one commit `item` is squashed into: what its agent wrote for it, with
    /// what the policy adds and leaves out.
    async fn squash_message(
        &self,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
    ) -> Result<String, SessionError> {
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            return Err(SessionError::UnknownItem(item));
        };
        let written = self.submitted_message(loaded, state, item).await?;
        Ok(state.squash_message(live, &item_branch(item), written.as_deref()))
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
        item: TaskId,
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
                    EventBody::MergeClaimed(MergeClaimed { task: item, commit }),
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
    pub(super) async fn merge_holder(
        &self,
        loaded: &Loaded,
        item: TaskId,
        commit: CommitId,
    ) -> Result<(Option<DeviceKey>, bool), SessionError> {
        let own = self.device();
        let (presence, now_ms) = self.presence_now();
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
        let own = self.device();
        let (presence, now_ms) = self.presence_now();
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
                sync_all(
                    &node,
                    workforce,
                    devices.clone(),
                    Some(self.shared_listener()),
                )
                .await;
            }
        };
        let _ = tokio::time::timeout(CLAIM_SETTLE, synced).await;
    }

    /// How the merge commit is signed, as the machine config says now.
    pub(super) fn merge_signing(&self) -> Result<CommitSigning, SessionError> {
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
    use wf_core::id::{SessionId, TaskId};
    use wf_core::session::CommitId;

    use super::{Attempt, MergeProgress, MergeQueue, MergeRequest, MergeStep};

    fn request(seed: u8, attempt: Attempt) -> MergeRequest {
        MergeRequest {
            item: TaskId::from_bytes([seed; 32]),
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
        assert_eq!(starts.recv().await, Some(TaskId::from_bytes([1; 32])));
        // The dispatcher only queues: it goes on while the first merge has not ended.
        queue.push(request(2, Attempt::Retry));
        queue.push(request(2, Attempt::Retry));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(starts.try_recv().is_err(), "the second waits for the first");

        release.notify_one();
        assert_eq!(starts.recv().await, Some(TaskId::from_bytes([2; 32])));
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
            [TaskId::from_bytes([1; 32]), TaskId::from_bytes([2; 32])]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_queue_says_which_merge_runs_which_check_and_what_waits_behind_it() {
        let queue = Arc::new(MergeQueue::default());
        let (first, second) = (TaskId::from_bytes([1; 32]), TaskId::from_bytes([2; 32]));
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

    #[tokio::test]
    async fn the_first_attempt_takes_the_place_of_a_queued_retry() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        queue.push(request(1, Attempt::Retry));
        queue.push(request(1, Attempt::First { session }));
        queue.push(request(1, Attempt::Retry));
        assert_eq!(queue.progress().len(), 1);
        assert_eq!(queue.next().await.attempt, Attempt::First { session });
    }

    #[tokio::test]
    async fn no_retry_is_queued_while_a_session_holds_its_first_attempt() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        let first_attempt = queue.reserve(request(1, Attempt::First { session }));
        queue.push(request(1, Attempt::Retry));
        assert_eq!(queue.progress(), [], "the retry waits");
        first_attempt.queue();
        queue.push(request(1, Attempt::Retry));
        assert_eq!(queue.progress().len(), 1);
        assert_eq!(queue.next().await.attempt, Attempt::First { session });
    }

    #[test]
    fn a_dropped_reservation_lets_retries_in() {
        let queue = MergeQueue::default();
        let session = SessionId::from_bytes([9; 32]);
        drop(queue.reserve(request(1, Attempt::First { session })));
        queue.push(request(1, Attempt::Retry));
        assert_eq!(queue.progress().len(), 1);
    }

    #[tokio::test]
    async fn a_retry_asked_for_while_the_merge_is_queued_or_made_adds_no_second_one() {
        let queue = MergeQueue::default();
        queue.push_unless_current(request(1, Attempt::Retry));
        queue.push_unless_current(request(1, Attempt::Retry));
        assert_eq!(queue.progress().len(), 1, "queued once");
        queue.next().await;
        queue.push_unless_current(request(1, Attempt::Retry));
        assert_eq!(queue.progress().len(), 1, "only the merge being made");
        queue.push_unless_current(request(2, Attempt::Retry));
        assert_eq!(queue.progress().len(), 2, "another item waits behind it");
    }
}

#[cfg(test)]
mod cannot_merge_tests {
    use std::path::Path;
    use std::time::Duration;

    use wf_core::id::TaskId;
    use wf_core::item::TaskState;
    use wf_vcs::testing::git_in;

    use super::super::testing::Scene;

    /// Makes `<wf>/git` sign merges with a fake gpg in `directory`, which fails while the file
    /// `locked` is there beside it, as 1Password does while it is locked. Returns that file.
    fn signer_that_fails_while_locked(bare: &Path, directory: &Path) -> std::path::PathBuf {
        let locked = directory.join("locked");
        std::fs::write(&locked, "").unwrap();
        let program = directory.join("sign");
        std::fs::write(
            &program,
            format!(
                "#!/bin/sh\n\
                 if [ -e '{}' ]; then echo 'error: 1Password: the agent is locked' >&2; exit 1; fi\n\
                 cat >/dev/null\n\
                 printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake\\n-----END PGP SIGNATURE-----\\n'\n\
                 printf '\\n[GNUPG:] SIG_CREATED \\n' >&2\n",
                locked.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        git_in(bare, &["config", "commit.gpgsign", "true"]);
        // Not the format of the global git config, whose signer is not this one.
        git_in(bare, &["config", "gpg.format", "openpgp"]);
        git_in(
            bare,
            &["config", "gpg.program", &program.display().to_string()],
        );
        locked
    }

    /// How often merging `item` failed, as the inbox of the device tells it.
    fn failures(scene: &Scene, item: TaskId) -> u32 {
        scene
            .faults()
            .cannot_merge
            .iter()
            .find(|failed| failed.item == item)
            .map_or(0, |failed| failed.failures)
    }

    async fn log_len(scene: &Scene) -> u64 {
        scene
            .loaded
            .storage
            .with(|replica| wf_store::EventStore::log_len(replica.store()).unwrap())
            .await
            .unwrap()
    }

    async fn notices(scene: &Scene, item: TaskId) -> Vec<String> {
        scene
            .comments(item)
            .await
            .into_iter()
            .map(|(_, text)| text)
            .filter(|text| text.starts_with("Could not merge"))
            .collect()
    }

    /// Waits until merging `item` failed `count` times.
    async fn failed(scene: &Scene, item: TaskId, count: u32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while failures(scene, item) < count {
            assert!(
                tokio::time::Instant::now() < deadline,
                "merging #{item:?} fails {count} times"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn approved_work_whose_signer_fails_is_told_once_waits_and_merges_once_it_works() {
        let mut scene = Scene::looking(crate::Intervals {
            retry_merge: Duration::from_millis(100),
            ..crate::Intervals::default()
        })
        .await;
        let signer = tempfile::tempdir().unwrap();
        let notified = signer.path().join("notified");
        scene.signs_merges_as_configured(&format!(
            "[notify]\ncommand = [\"sh\", \"-c\", \"echo \\\"$0 $1\\\" >> '{}'\", \"{{kind}}\", \"{{item}}\"]\n",
            notified.display()
        ));
        let locked = signer_that_fails_while_locked(&scene.bare(), signer.path());
        scene.tip_at_main().await;
        let reviewed = scene.commit("reviewed");
        let (item, _) = scene.submitted(reviewed).await;

        failed(&scene, item, 1).await;
        // Written after the failure is noted.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut notice = notices(&scene, item).await;
        while notice.is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the item says why it does not merge"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
            notice = notices(&scene, item).await;
        }
        assert_eq!(notice.len(), 1, "{notice:?}");
        assert!(notice[0].contains("1Password"), "{notice:?}");
        let cannot_merge = scene.faults().cannot_merge;
        assert_eq!(
            (cannot_merge[0].item, cannot_merge[0].commit),
            (item, reviewed)
        );

        let told = format!("cannot_merge {}", wf_core::id::HashId::short(&item));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !std::fs::read_to_string(&notified).is_ok_and(|text| text.contains(&told)) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the principal is notified"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Tried again, each later than the one before, without a word in the log.
        let before = log_len(&scene).await;
        failed(&scene, item, 4).await;
        assert_eq!(log_len(&scene).await, before, "the log does not grow");
        std::fs::remove_file(&locked).unwrap();
        let state = scene
            .wait_for("the merge once the signer works", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        assert_eq!(
            state
                .target_tip(&wf_core::testing::main_branch())
                .unwrap()
                .cause,
            wf_core::target::MoveCause::Merge { task: item }
        );
        assert!(scene.faults().cannot_merge.is_empty());
        assert_eq!(notices(&scene, item).await.len(), 1);
        let notified = std::fs::read_to_string(&notified).unwrap();
        assert_eq!(notified.matches(&told).count(), 1, "{notified}");
    }
}
#[cfg(test)]
mod landing_tests {
    use std::collections::BTreeSet;

    use wf_core::id::{HashId, SessionId, TaskId};
    use wf_core::item::{TaskEntry, TaskState};
    use wf_core::policy::DEFAULT_POLICY_TOML;
    use wf_core::session::CommitId;
    use wf_core::testing::*;
    use wf_vcs::testing::git_in;
    use wf_vcs::{CommitSigning, GitCli, Landing, MergeOutcome, MergeTree, SquashAuthor};

    use super::super::testing::Scene;
    use super::{Attempt, MergeRequest};

    /// Stands for the short id of the task.
    const SHORT: &str = "task";

    /// Submitted work, a commit each on `one.txt` and `two.txt`, under a policy that lands it as
    /// `landing` says. The principal has yet to review it, so the daemon merges nothing by itself
    /// and only the test does.
    async fn submitted(landing: &str) -> (Scene, TaskId, SessionId, CommitId) {
        let mut scene = Scene::new().await;
        scene.tip_at_main().await;
        let source = DEFAULT_POLICY_TOML.replace(
            "mode = \"local\"",
            &format!("mode = \"local\"\nlanding = \"{landing}\""),
        );
        let state = scene.state().await;
        let fixture = &scene.fixture;
        let set = fixture.policy_set(&state, 0, scene.clock + 1, &fixture.founder, &source);
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, set).await;
        scene.repository.work("work", "one.txt", "one");
        let worktree = scene.repository.worktree_path("work");
        scene.repository.write(&worktree, "two.txt", "two");
        let reviewed = scene.repository.commit(&worktree, "change two.txt");
        scene.fetch("work", "refs/test/work");
        let (item, session) = scene.submitted(reviewed).await;
        (scene, item, session, reviewed)
    }

    async fn merge(scene: &Scene, item: TaskId, session: SessionId, reviewed: CommitId) {
        let request = MergeRequest {
            item,
            commit: reviewed,
            because: None,
            attempt: Attempt::First { session },
        };
        scene
            .daemon
            .merge_item(scene.fixture.workforce(), &scene.loaded, request)
            .await
            .unwrap();
    }

    /// The reviewed commit, the one it landed as, and where the target was before, of each merge
    /// of `item`.
    async fn merges(scene: &Scene, item: TaskId) -> Vec<(CommitId, CommitId, Option<CommitId>)> {
        let state = scene.state().await;
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            panic!("the item is live");
        };
        live.merges()
            .map(|merge| (merge.reviewed, merge.commit, merge.onto))
            .collect()
    }

    fn landed_refs(scene: &Scene) -> String {
        git_in(&scene.bare(), &["for-each-ref", "refs/wf/landed"])
    }

    #[tokio::test]
    async fn commits_are_replayed_onto_a_target_that_moved_after_the_submission() {
        let (scene, item, session, reviewed) = submitted("commits").await;
        let pushed = scene.commit("pushed");
        scene.push("pushed");
        assert_eq!(scene.follow().await, Some(pushed));

        merge(&scene, item, session, reviewed).await;
        let landed = scene.main();
        let subjects = git_in(
            &scene.bare(),
            &[
                "log",
                "--reverse",
                "--format=%s",
                &format!("{pushed}..main"),
            ],
        );
        assert_eq!(subjects, "change one.txt\nchange two.txt");
        assert_eq!(
            merges(&scene, item).await,
            [(reviewed, landed, Some(pushed))]
        );
        let state = scene.state().await;
        assert_eq!(state.live_state(item), Some(TaskState::Done));
        assert_eq!(state.target_commit(&main_branch()), Some(landed));
        assert_eq!(landed_refs(&scene), "", "only the log names it now");
    }

    #[tokio::test]
    async fn commits_that_conflict_with_a_target_that_moved_send_the_task_back() {
        for landing in ["commits", "squash"] {
            let (scene, item, session, reviewed) = submitted(landing).await;
            let pushed = scene.repository.work("pushed", "one.txt", "other");
            scene.fetch("pushed", "refs/heads/main");
            assert_eq!(scene.follow().await, Some(pushed));

            merge(&scene, item, session, reviewed).await;
            assert_eq!(scene.main(), pushed);
            assert_eq!(
                scene.state().await.live_state(item),
                Some(TaskState::Open),
                "{landing}"
            );
            let said = scene.comments(item).await;
            assert!(
                said.iter()
                    .any(|(_, text)| text.contains("conflicts in one.txt")),
                "{said:?}"
            );
        }
    }

    #[tokio::test]
    async fn work_whose_landing_lost_a_fork_lands_again_on_the_winner() {
        for (landing, subjects) in [
            ("commits", "change one.txt\nchange two.txt"),
            ("squash", &*format!("Merge #{SHORT}: work")),
        ] {
            let (scene, item, session, reviewed) = submitted(landing).await;
            let winner = scene.commit("winner");
            let before = scene.main();
            let apart = scene.written_apart(&scene.state().await, target_moved(winner, before));

            merge(&scene, item, session, reviewed).await;
            let lost = scene.main();
            assert_eq!(merges(&scene, item).await, [(reviewed, lost, Some(before))]);
            scene.receive(apart).await;
            assert_eq!(scene.follow().await, Some(winner));
            assert_eq!(scene.main(), winner);

            merge(&scene, item, session, reviewed).await;
            let landed = scene.main();
            assert_ne!(landed, lost);
            let range = format!("{winner}..main");
            let log = git_in(&scene.bare(), &["log", "--reverse", "--format=%s", &range]);
            assert_eq!(log.replace(&HashId::short(&item), SHORT), subjects);
            let again = (reviewed, landed, Some(winner));
            assert!(merges(&scene, item).await.contains(&again), "{landing}");
        }
    }

    #[tokio::test]
    async fn work_that_landed_before_the_log_said_so_does_not_land_twice() {
        let (scene, item, session, reviewed) = submitted("squash").await;
        // As a daemon leaves it that stops right after it moved the target.
        let git = GitCli::open(&scene.bare()).unwrap();
        let landing = Landing::Squash {
            message: "Count".into(),
            author: SquashAuthor::OfTheWork,
        };
        let signing = CommitSigning::Unsigned;
        let worktree = scene.repository.worktree_path("replay");
        let made = git
            .landing_tree(
                "main",
                reviewed,
                &BTreeSet::new(),
                &landing,
                &signing,
                &worktree,
            )
            .unwrap();
        let MergeTree::Clean { base, tree, head } = made else {
            panic!("{made:?}");
        };
        let landed = git
            .land("main", base, tree, head, reviewed, &landing, &signing)
            .unwrap();
        let MergeOutcome::Merged { commit: landed } = landed else {
            panic!("{landed:?}");
        };

        merge(&scene, item, session, reviewed).await;
        assert_eq!(scene.main(), landed);
        assert_eq!(merges(&scene, item).await, [(reviewed, landed, None)]);
        assert_eq!(scene.state().await.live_state(item), Some(TaskState::Done));
        assert_eq!(landed_refs(&scene), "");
    }
}
