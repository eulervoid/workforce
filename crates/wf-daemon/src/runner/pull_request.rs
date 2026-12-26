//! The merge task in merge mode `origin` (SPEC §10): approved work goes to the origin as a pull
//! request, the origin decides the merge, and the daemon follows what becomes of it. What follows
//! for a task is decided in `wf-core::lifecycle` ([`State::after_pull_request`]); this carries it
//! out on the device that holds the merge, as `[merge] requires` and the claim say. No check runs
//! here: the origin's own checks and branch protection decide.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};

use wf_core::event::{CommentKind, Commented, EventBody, Merged};
use wf_core::history::{PullRequestText, unnamed_branch};
use wf_core::id::{CommentId, EventId, HashId, TaskId, WorkforceId};
use wf_core::identity::{Actor, PrincipalKey};
use wf_core::item::{TaskEntry, TaskState};
use wf_core::lifecycle::{AfterPullRequest, AtOrigin, OriginWait, OriginWork, PullRequestState};
use wf_core::policy::{
    AttributionConfig, LandingConfig, MergeMode, RemoteUrl, TaskReferenceConfig,
};
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_vcs::{Forge, ForgeError, GitCli, Landing, OriginPush, PullRequest, task_branch};

use super::merge::{AutoMerge, Claiming, MergeProgress, MergeStep};
use super::target::TargetAt;
use super::{SessionError, blocking};
use crate::machine_config::MergeSigningConfig;
use crate::{Daemon, Loaded};

/// The names the branch of a task can have at the origin.
#[derive(Clone, Debug)]
struct OriginBranches {
    /// By the policy as it is now: what a new pull request gets.
    current: String,
    /// By a policy that says otherwise about naming the task: a pull request opened before the
    /// policy changed keeps its branch.
    other: String,
}

/// The pull request of a task as [`find_at_origin`] found it.
struct Found {
    pull_request: Option<PullRequest>,
    /// The branch it has, or gets once it is opened.
    branch: String,
    at_origin: AtOrigin,
}

/// The open pull requests whose items this device holds the merge of, as the forge last said:
/// what the principal sees of them while they wait at the origin.
#[derive(Default)]
pub(crate) struct PullRequests {
    open: Mutex<BTreeMap<TaskId, OpenPullRequest>>,
}

struct OpenPullRequest {
    url: String,
    waits_for: OriginWait,
    auto_merge: AutoMerge,
}

impl PullRequests {
    /// Remembers what `pull_request` of `item` is, or forgets it unless it is open.
    fn found(
        &self,
        item: TaskId,
        pull_request: Option<&PullRequest>,
        state: Option<&PullRequestState>,
    ) {
        match (pull_request, state) {
            (
                Some(pull_request),
                Some(PullRequestState::Open {
                    waits_for,
                    auto_merge,
                    ..
                }),
            ) => {
                // A refusal holds until auto-merge is on, or the next try goes through.
                let auto_merge = match (auto_merge, self.lock().remove(&item)) {
                    (true, _) => AutoMerge::On,
                    (false, Some(known))
                        if matches!(known.auto_merge, AutoMerge::Refused { .. }) =>
                    {
                        known.auto_merge
                    }
                    (false, Some(_) | None) => AutoMerge::Off,
                };
                self.open(item, pull_request, *waits_for, auto_merge);
            }
            (_, Some(PullRequestState::Merged { .. } | PullRequestState::Closed) | None)
            | (None, Some(PullRequestState::Open { .. })) => {
                self.lock().remove(&item);
            }
        }
    }

    /// Remembers that `pull_request` of `item` is open and waits for `waits_for`, with
    /// `auto_merge`.
    fn open(
        &self,
        item: TaskId,
        pull_request: &PullRequest,
        waits_for: OriginWait,
        auto_merge: AutoMerge,
    ) {
        let url = pull_request.url.clone();
        let open = OpenPullRequest {
            url,
            waits_for,
            auto_merge,
        };
        self.lock().insert(item, open);
    }

    /// Remembers what became of turning on auto-merge for the open pull request of `item`.
    fn auto_merge(&self, item: TaskId, auto_merge: AutoMerge) {
        if let Some(open) = self.lock().get_mut(&item) {
            open.auto_merge = auto_merge;
        }
    }

    /// Forgets the pull requests of the items `followed` says no.
    fn retain(&self, followed: impl Fn(TaskId) -> bool) {
        self.lock().retain(|item, _| followed(*item));
    }

    /// The open pull requests, by item.
    pub(crate) fn progress(&self) -> Vec<MergeProgress> {
        self.lock()
            .iter()
            .map(|(item, open)| MergeProgress {
                item: *item,
                step: MergeStep::AtOrigin {
                    url: open.url.clone(),
                    waits_for: open.waits_for,
                    auto_merge: open.auto_merge.clone(),
                },
            })
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<TaskId, OpenPullRequest>> {
        self.open
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Follows the pull requests of a workforce in merge mode `origin` for as long as the daemon runs
/// and its storage does: every [`Intervals::ask_origin`](crate::Intervals) while there is work at the origin, when the
/// work or the target changes in the log, as when the origin's target moved, and when the principal
/// asks to try a merge again.
pub(crate) async fn run_pull_requests(
    daemon: Weak<Daemon>,
    workforce: WorkforceId,
    loaded: Arc<Loaded>,
) {
    let Some((mut halted, ask_origin)) = daemon.upgrade().map(|strong| {
        (
            strong.halted.subscribe(),
            strong.launch.intervals.ask_origin,
        )
    }) else {
        return;
    };
    let mut heads = loaded.storage.watch_heads();
    let mut ask = tokio::time::interval(ask_origin);
    ask.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut asked_for = None;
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
            _ = ask.tick() => false,
            () = loaded.ask_forge.notified() => false,
        };
        let Some(strong) = daemon.upgrade() else {
            return;
        };
        let Ok(now) = strong
            .read(&loaded, |state| {
                state
                    .work_at_origin()
                    .into_iter()
                    .map(|work| {
                        let target = state.target_of_id(work.item);
                        let tip = target.and_then(|target| state.target_commit(target));
                        (work, tip)
                    })
                    .collect::<Vec<_>>()
            })
            .await
        else {
            return;
        };
        // A change of the log asks only when it changes the work or its target.
        if log_changed && asked_for.as_ref() == Some(&now) {
            continue;
        }
        let mut forge_failed = None;
        for (work, _) in &now {
            match strong.follow_pull_request(workforce, &loaded, *work).await {
                Ok(()) => {}
                Err(SessionError::Forge(error)) => {
                    forge_failed.get_or_insert_with(|| crate::explain(&error));
                }
                Err(error) => tracing::warn!(
                    "could not follow the pull request of #{}: {}",
                    work.item.short(),
                    crate::explain(&error)
                ),
            }
        }
        loaded
            .pull_requests
            .retain(|item| now.iter().any(|(work, _)| work.item == item));
        match forge_failed {
            Some(what) => strong.faults.note_forge_unusable(workforce, what),
            None => strong.faults.forge_usable(workforce),
        }
        asked_for = Some(now);
    }
}

impl Daemon {
    /// The forge of the origin `repository`.
    fn forge(&self, repository: &RemoteUrl) -> Arc<dyn Forge> {
        if let Some(forge) = self.forge.get() {
            return Arc::clone(forge);
        }
        Arc::new(wf_vcs::GhCli::new(repository.clone()))
    }

    /// Asks the origin about the pull request of `work`, if this device holds its merge, and does
    /// what follows: opens it, pushes again, finishes the task, or sends it back.
    async fn follow_pull_request(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        work: OriginWork,
    ) -> Result<(), SessionError> {
        let state = self.snapshot(loaded).await?;
        let policy = &state.policy().ok_or(SessionError::NoPolicy)?.policy;
        let MergeMode::Origin {
            repository,
            auto_merge,
        } = &policy.merge.mode
        else {
            return Ok(());
        };
        let (repository, auto_merge) = (repository.clone(), *auto_merge);
        let (attribution, landing_config) = (policy.commits.attribution, policy.merge.landing);
        let OriginWork { item, commit } = work;
        let target_branch = state
            .target_of_id(item)
            .ok_or(SessionError::UnknownTask(item))?
            .clone();
        let target = target_branch.to_string();
        let tip = state.target_commit(&target_branch);
        let principal = self.principal_of_device(&state)?;
        let landing = self.landing(loaded, &state, item).await?;
        let branches = self.origin_branches(loaded, &state, item).await?;
        drop(state);
        // The daemon makes and signs the squashed commit: with the key of this device it would
        // name the workforce, as for a merge in mode `local`.
        if landing_config == LandingConfig::Squash
            && attribution == AttributionConfig::Principal
            && self.machine_config()?.commits.merge_signing == MergeSigningConfig::Device
        {
            let (holder, may_merge) = self.merge_holder(loaded, item, commit).await?;
            // Only the device that would push says so.
            if may_merge && holder.is_none_or(|holder| holder == self.device()) {
                self.faults.note_cannot_merge(
                    workforce,
                    item,
                    commit,
                    crate::explain(&SessionError::DeviceSignsForPrincipal),
                    self.launch.intervals.retry_merge,
                );
            }
            return Ok(());
        }
        self.faults.merged(workforce, item);
        // Another device that is there holds it: it follows the pull request.
        if !self
            .hold_merge(workforce, loaded, principal, item, commit, Claiming::Claim)
            .await?
        {
            loaded.pull_requests.found(item, None, None);
            return Ok(());
        }
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Ok(());
        };
        let forge = self.forge(&repository);
        let Found {
            pull_request,
            branch,
            at_origin: found,
        } = {
            let (forge, git, landing) = (Arc::clone(&forge), git.clone(), landing.clone());
            blocking(move || find_at_origin(forge.as_ref(), &git, branches, tip, commit, &landing))
                .await??
        };
        loaded
            .pull_requests
            .found(item, pull_request.as_ref(), found.pull_request.as_ref());
        let after = self
            .read(loaded, move |state| state.after_pull_request(work, &found))
            .await?;
        let url = pull_request
            .as_ref()
            .map(|pull_request| pull_request.url.clone());
        let named = url.as_deref().unwrap_or("of this task");
        let comment = |text: String| async move {
            let written = self
                .author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Commented(Commented::plain(item.into(), text)),
                )
                .await?;
            Ok::<_, SessionError>(CommentId::from(written.id()))
        };
        let blocker = |text: String| async move {
            let state = self.snapshot(loaded).await?;
            self.comment_to_principal(loaded, &state, principal, item, CommentKind::Blocker, text)
                .await
        };
        let push = |tip: CommitId| {
            let (git, branch, landing) = (git.clone(), branch.clone(), landing.clone());
            let signing = self.merge_signing();
            async move {
                let signing = signing?;
                blocking(move || {
                    let known = match (&landing, git.origin_branch(&branch)?) {
                        // A device that pushed and stopped before it opened the pull request made
                        // another commit of the same work.
                        (Landing::Squash { .. }, None) => git.fetch_origin_branch(&branch)?,
                        (Landing::Squash { .. } | Landing::Merge { .. } | Landing::Commits, at) => {
                            at
                        }
                    };
                    let pushed = git.commit_for_origin(known, tip, commit, &landing, &signing)?;
                    Ok::<_, SessionError>(git.push_to_origin(&branch, pushed)?)
                })
                .await?
            }
        };
        let not_pushed = || {
            blocker(format!(
                "`{branch}` at the origin is not where this device last pushed or fetched it, \
                 so the reviewed commit {} was not pushed over it. Put the branch back at the \
                 origin, or cancel the task, then resolve this.",
                commit.short()
            ))
        };
        match after {
            AfterPullRequest::Nothing => {}
            AfterPullRequest::Open => {
                // The origin has no such branch to open it into: the inbox says so, and the next
                // pass looks again.
                let tip = match self
                    .follow_target(workforce, loaded, &target_branch)
                    .await?
                {
                    TargetAt::Missing | TargetAt::Awaited => return Ok(()),
                    TargetAt::Tip { at } => at,
                    TargetAt::Unrelated { branch, .. } => branch,
                    TargetAt::Elsewhere => {
                        let Some(tip) = tip else {
                            return Ok(());
                        };
                        tip
                    }
                };
                if push(tip).await? == OriginPush::Rejected {
                    not_pushed().await?;
                    return Ok(());
                }
                let state = self.snapshot(loaded).await?;
                let Some(TaskEntry::Live(live)) = state.task(item) else {
                    return Ok(());
                };
                let written = self.submitted_message(loaded, &state, item).await?;
                let PullRequestText { title, body } =
                    state.pull_request_text(live, commit, &task_branch(item), written.as_deref());
                drop(state);
                let opened = {
                    let (forge, branch, target) =
                        (Arc::clone(&forge), branch.clone(), target.clone());
                    blocking(move || forge.open(&branch, &target, &title, &body)).await??
                };
                comment(format!(
                    "Opened the pull request {} into {target}.",
                    opened.url
                ))
                .await?;
                // Just opened, the forge has yet to work out what it waits for.
                loaded
                    .pull_requests
                    .open(item, &opened, OriginWait::Origin, AutoMerge::Off);
                if auto_merge {
                    self.turn_on_auto_merge(loaded, item, forge, opened, landing_config)
                        .await?;
                }
            }
            AfterPullRequest::TurnOnAutoMerge => {
                if let Some(pull_request) = pull_request {
                    self.turn_on_auto_merge(loaded, item, forge, pull_request, landing_config)
                        .await?;
                }
            }
            AfterPullRequest::Push => {
                let Some(tip) = tip else {
                    return Ok(());
                };
                if push(tip).await? == OriginPush::Rejected {
                    not_pushed().await?;
                }
            }
            AfterPullRequest::Merged { commit: merged } => {
                self.author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Merged(Merged {
                        task: item,
                        reviewed: commit,
                        commit: merged,
                        target: target_branch,
                        // The origin's target moved there with a move of its own.
                        onto: None,
                    }),
                )
                .await?;
                self.finish_at_origin(loaded, principal, &git, work, branch)
                    .await?;
            }
            AfterPullRequest::MoveToDone => {
                self.finish_at_origin(loaded, principal, &git, work, branch)
                    .await?;
            }
            AfterPullRequest::Conflicts { back_to } => {
                let written = comment(format!(
                    "The pull request {named} conflicts with {target}. The next session \
                     resolves it: its submission rebases the branch onto {target}, and once \
                     approved the same pull request goes on."
                ))
                .await?;
                if let Some(open) = back_to {
                    self.move_task(loaded, principal, item, open, Some(written), None)
                        .await?;
                }
            }
            AfterPullRequest::Closed => {
                blocker(format!(
                    "The pull request {named} was closed without merging. Reopen it at the \
                     origin and resolve this, or cancel the task; nothing is pushed again \
                     until then."
                ))
                .await?;
            }
        }
        Ok(())
    }

    /// The names the branch of `item` can have at the origin. The one without the task is made
    /// from the event that created it: its title may have been edited since.
    async fn origin_branches(
        &self,
        loaded: &Loaded,
        state: &State,
        item: TaskId,
    ) -> Result<OriginBranches, SessionError> {
        let created = loaded
            .storage
            .with(move |replica| wf_store::EventStore::event(replica.store(), &EventId::from(item)))
            .await??;
        let title = match created.map(|event| event.content.body) {
            Some(EventBody::TaskCreated(created)) => created.title,
            Some(_) | None => return Err(SessionError::UnknownTask(item)),
        };
        let (named, unnamed) = (task_branch(item), unnamed_branch(item, &title));
        let (current, other) = match state.history_config().task_reference {
            TaskReferenceConfig::Included | TaskReferenceConfig::Trailer => (named, unnamed),
            TaskReferenceConfig::Omitted => (unnamed, named),
        };
        Ok(OriginBranches { current, other })
    }

    /// Turns on the origin's auto-merge for `pull_request` of `item`, to merge as `landing` says. A forge that refuses it
    /// leaves the pull request waiting on the principal, and is asked again on the next pass; one
    /// that cannot be asked is a fault of the machine, as for any call.
    async fn turn_on_auto_merge(
        &self,
        loaded: &Loaded,
        item: TaskId,
        forge: Arc<dyn Forge>,
        pull_request: PullRequest,
        landing: LandingConfig,
    ) -> Result<(), SessionError> {
        let turned_on = blocking(move || forge.enable_auto_merge(&pull_request, landing)).await?;
        let auto_merge = match turned_on {
            Ok(()) => AutoMerge::On,
            // The forge answered and said no.
            Err(error @ (ForgeError::Gh { .. } | ForgeError::RepositoryUnavailable { .. })) => {
                let why = crate::explain(&error);
                tracing::info!(
                    "#{}: the origin refused to turn on auto-merge: {why}",
                    item.short()
                );
                AutoMerge::Refused { why }
            }
            Err(
                error @ (ForgeError::GhMissing
                | ForgeError::NotLoggedIn
                | ForgeError::Network { .. }
                | ForgeError::TimedOut { .. }
                | ForgeError::Spawn(_)
                | ForgeError::UnexpectedOutput { .. }),
            ) => return Err(error.into()),
        };
        loaded.pull_requests.auto_merge(item, auto_merge);
        Ok(())
    }

    /// Moves the task of merged `work` to `done`, where the refs pass removes its branch and
    /// agent repository, and deletes its `branch` at the origin.
    async fn finish_at_origin(
        &self,
        loaded: &Loaded,
        principal: PrincipalKey,
        git: &GitCli,
        work: OriginWork,
        branch: String,
    ) -> Result<(), SessionError> {
        self.move_task(loaded, principal, work.item, TaskState::Done, None, None)
            .await?;
        let git = git.clone();
        if let Err(error) = blocking(move || git.delete_origin_branch(&branch)).await? {
            tracing::warn!(
                "could not delete the branch of #{} at the origin: {}",
                work.item.short(),
                crate::explain(&error)
            );
        }
        Ok(())
    }
}

/// The latest pull request of a task and what the merge task needs to know of it: what became of
/// it, whether its branch at the origin has the work reviewed at `commit` as `landing` puts it
/// there, and whether `tip`, the target as the log has it, has its merge. A branch a pull request
/// has, which this repository never pushed nor fetched, is fetched first, as on a device that takes
/// over from another.
fn find_at_origin(
    forge: &dyn Forge,
    git: &GitCli,
    branches: OriginBranches,
    tip: Option<CommitId>,
    commit: CommitId,
    landing: &Landing,
) -> Result<Found, SessionError> {
    let OriginBranches { current, other } = branches;
    let (pull_request, branch) = match forge.find(&current)? {
        Some(pull_request) => (Some(pull_request), current),
        None => match forge.find(&other)? {
            Some(pull_request) => (Some(pull_request), other),
            None => (None, current),
        },
    };
    let state = match &pull_request {
        Some(pull_request) => Some(forge.state(pull_request)?),
        None => None,
    };
    let branch_at = match (git.origin_branch(&branch)?, &pull_request) {
        (None, Some(_)) => git.fetch_origin_branch(&branch)?,
        (known, _) => known,
    };
    let branch_has_work = match (&state, branch_at, tip) {
        (Some(PullRequestState::Open { .. }), Some(at), Some(tip)) => {
            git.has_work(at, tip, commit, landing)?
        }
        // Only what is open is pushed again.
        (
            Some(
                PullRequestState::Open { .. }
                | PullRequestState::Merged { .. }
                | PullRequestState::Closed,
            )
            | None,
            _,
            _,
        ) => false,
    };
    let merge_in_target = match (&state, tip) {
        (Some(PullRequestState::Merged { commit }), Some(tip)) => {
            git.has_commit(*commit)? && git.is_ancestor(*commit, tip)?
        }
        (Some(PullRequestState::Merged { .. }), None)
        | (Some(PullRequestState::Open { .. } | PullRequestState::Closed) | None, _) => false,
    };
    Ok(Found {
        pull_request,
        branch,
        at_origin: AtOrigin {
            pull_request: state,
            branch_has_work,
            merge_in_target,
        },
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use wf_core::event::{Change, CommentKind, Commented, EventBody};
    use wf_core::history::unnamed_branch;
    use wf_core::id::{HashId, TaskId};
    use wf_core::item::{TaskEntry, TaskState};
    use wf_core::lifecycle::{Mergeable, OriginWait, PullRequestState};

    use super::super::merge::{AutoMerge, MergeProgress, MergeStep};
    use wf_core::session::{CommitId, Verdict};
    use wf_core::testing::*;
    use wf_vcs::testing::{FakeForge, OpenedPullRequest, git_in};

    use super::super::target::TargetAt;
    use super::super::testing::Scene;

    /// A daemon in merge mode `origin`, with a bare copy of the repository as the origin and a
    /// fake forge beside it.
    struct AtOrigin {
        scene: Scene,
        forge: Arc<FakeForge>,
        origin: PathBuf,
    }

    impl AtOrigin {
        async fn new() -> Self {
            Self::with("", "").await
        }

        /// With more keys of `[merge]`, and `more` after the policy.
        async fn with(merge_keys: &str, more: &str) -> Self {
            let mut scene = Scene::new().await;
            let forge = Arc::new(FakeForge::default());
            scene.daemon.use_forge(forge.clone());
            scene.tip_at_main().await;
            let origin = scene.origin_mode_with(None, merge_keys, more).await;
            Self {
                scene,
                forge,
                origin,
            }
        }

        /// Work on a new item, submitted at a commit of `branch` and approved by the principal.
        async fn approved(&mut self, branch: &str) -> (TaskId, CommitId) {
            let reviewed = self.scene.commit(branch);
            let (item, _) = self.scene.submitted(reviewed).await;
            self.approve(item, reviewed).await;
            (item, reviewed)
        }

        async fn approve(&mut self, item: TaskId, reviewed: CommitId) {
            let founder = self.scene.fixture.founder_actor();
            self.scene
                .write(0, founder, verdict(item, reviewed, Verdict::Approve))
                .await;
        }

        /// Waits until the forge has opened `count` pull requests, and returns them.
        async fn opened(&self, count: usize) -> Vec<OpenedPullRequest> {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let opened = self.forge.pull_requests();
                if opened.len() >= count {
                    assert_eq!(opened.len(), count);
                    return opened;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "a pull request opens"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Waits until the task has a comment of `kind` that contains `text`.
        async fn commented(&self, item: TaskId, kind: CommentKind, text: &str) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !self
                .scene
                .comments(item)
                .await
                .iter()
                .any(|(written, said)| *written == kind && said.contains(text))
            {
                assert!(tokio::time::Instant::now() < deadline, "comments {text:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        async fn said(&self, item: TaskId, text: &str) -> usize {
            self.scene
                .comments(item)
                .await
                .iter()
                .filter(|(_, said)| said.contains(text))
                .count()
        }

        /// Where `branch` is at the origin, if it is there. One git call, so a daemon that deletes
        /// the branch meanwhile cannot fail it.
        fn at_origin(&self, branch: &str) -> Option<CommitId> {
            let listed = git_in(
                &self.origin,
                &[
                    "for-each-ref",
                    "--format=%(objectname)",
                    &format!("refs/heads/{branch}"),
                ],
            );
            (!listed.is_empty()).then(|| CommitId::Git(listed.parse().unwrap()))
        }

        /// Waits until `branch` is gone from the origin.
        async fn removed_at_origin(&self, branch: &str) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while self.at_origin(branch).is_some() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "{branch} is removed at the origin"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// The origin merges `branch` of the repository into its `main` with a merge commit, as
        /// GitHub merges a pull request, and the daemon writes the move of the target.
        async fn merge_at_origin(&self, branch: &str) -> CommitId {
            let checkout = self.scene.repository.directory();
            git_in(
                &checkout,
                &[
                    "merge",
                    "--no-ff",
                    "--quiet",
                    "-m",
                    "Merge pull request",
                    branch,
                ],
            );
            let merged = self.scene.repository.main();
            self.scene.move_origin(&self.origin, "main");
            self.scene.fetch_origin().await;
            assert_eq!(self.scene.follow().await, Some(merged));
            merged
        }

        fn ask_forge(&self) {
            self.scene.loaded.ask_forge.notify_one();
        }

        /// Waits until the daemon's merges are `expected`.
        async fn merges_are(&self, expected: Vec<MergeProgress>) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let merges = self.scene.loaded.pull_requests.progress();
                if merges == expected {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "merges are {expected:?}, not {merges:?}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Waits until the faults of the machine are as `done` says, and returns them.
        async fn faults_until(
            &self,
            done: impl Fn(&crate::MachineFaults) -> bool,
        ) -> crate::MachineFaults {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let faults = self.scene.faults();
                if done(&faults) {
                    return faults;
                }
                assert!(tokio::time::Instant::now() < deadline, "{faults:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    fn branch_of(item: TaskId) -> String {
        wf_vcs::task_branch(item)
    }

    const WRITTEN: &str = "Parse durations\n\nHours and minutes, such as `1h 30m`.";

    impl AtOrigin {
        /// Two commits on the new `branch`, and returns the last.
        fn two_commits(&self, branch: &str) -> CommitId {
            let repository = &self.scene.repository;
            repository.work(branch, &format!("{branch}.txt"), "x\n");
            let worktree = repository.worktree_path(branch);
            repository.write(&worktree, "second.txt", "x\n");
            let last = repository.commit(&worktree, "wip");
            self.scene.fetch(branch, &format!("refs/test/{branch}"));
            last
        }

        /// Work of two commits on a new item `title`, which its agent submitted with the message
        /// `written`. Not approved yet.
        async fn written(
            &mut self,
            title: &str,
            branch: &str,
            written: &str,
        ) -> (TaskId, CommitId) {
            let reviewed = self.two_commits(branch);
            let founder = self.scene.fixture.founder_actor();
            self.scene
                .write(0, founder.clone(), define_agent("coder"))
                .await;
            let item: TaskId = self
                .scene
                .write(0, founder, create(title))
                .await
                .id()
                .into();
            self.submit(item, reviewed, written).await;
            (item, reviewed)
        }

        /// A session on `item` submits `reviewed` with the message `written`.
        async fn submit(&mut self, item: TaskId, reviewed: CommitId, written: &str) {
            let founder = self.scene.fixture.founder_actor();
            let session = self
                .scene
                .write(0, founder.clone(), start_session("coder", item))
                .await
                .id()
                .into();
            let agent = self.scene.fixture.agent_actor("coder", session);
            let message = EventBody::Commented(Commented {
                kind: CommentKind::CommitMessage,
                ..Commented::plain(item.into(), written)
            });
            self.scene.write(0, agent, message).await;
            let daemon = self.scene.daemon_actor();
            self.scene
                .write(0, daemon, moved(item, TaskState::Review))
                .await;
            self.scene
                .write(0, founder, submit_session(session, reviewed))
                .await;
        }

        /// What git shows of `commit` at the origin in `format`.
        fn shown_at_origin(&self, commit: CommitId, format: &str) -> String {
            git_in(
                &self.origin,
                &[
                    "log",
                    "-1",
                    &format!("--format={format}"),
                    &commit.to_string(),
                ],
            )
            .trim_end()
            .to_string()
        }

        /// Waits until the daemon has gone over the open pull request twice more: what the first
        /// pass would do to the branch is done.
        async fn followed(&self, item: TaskId, pull_request: &wf_vcs::PullRequest) {
            for waits_for in [OriginWait::Review, OriginWait::Merge] {
                self.forge.set_state(
                    pull_request,
                    PullRequestState::Open {
                        mergeable: Mergeable::Yes,
                        waits_for,
                        auto_merge: false,
                    },
                );
                self.ask_forge();
                self.merges_are(vec![MergeProgress {
                    item,
                    step: MergeStep::AtOrigin {
                        url: pull_request.url.clone(),
                        waits_for,
                        auto_merge: AutoMerge::Off,
                    },
                }])
                .await;
            }
        }
    }

    #[tokio::test]
    async fn a_pull_request_of_a_history_without_tasks_and_agents_names_neither() {
        let mut origin = AtOrigin::with(
            "task_reference = \"omitted\"\n",
            "\n[commits]\nattribution = \"principal\"\n",
        )
        .await;
        let title = "wf: parse durations";
        let (item, reviewed) = origin.written(title, "work", WRITTEN).await;
        let founder = origin.scene.fixture.founder_actor();
        let renamed = edit(item, Change::Title("Units, by @ada/coder".into()));
        origin.scene.write(0, founder, renamed).await;
        origin.approve(item, reviewed).await;

        let pull_request = origin.opened(1).await.remove(0);
        let branch = &pull_request.branch;
        assert_eq!(*branch, unnamed_branch(item, title), "as it was created");
        assert!(branch.starts_with("parse-durations-"), "{branch}");
        assert_eq!(pull_request.title, "Parse durations");
        assert_eq!(pull_request.body, "Hours and minutes, such as `1h 30m`.");
        assert_eq!(origin.at_origin(branch), Some(reviewed));
        assert_eq!(origin.at_origin(&branch_of(item)), None);

        let merged = origin.merge_at_origin("work").await;
        origin.forge.set_state(
            &pull_request.pull_request,
            PullRequestState::Merged { commit: merged },
        );
        origin.ask_forge();
        origin
            .scene
            .wait_for("the task is done", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        origin.removed_at_origin(branch).await;
    }

    #[tokio::test]
    async fn squashed_work_is_pushed_as_one_commit_once_and_again_after_a_rebase() {
        let mut origin =
            AtOrigin::with("landing = \"squash\"\ntask_reference = \"omitted\"\n", "").await;
        let main = origin.scene.main();
        let (item, reviewed) = origin.written("Units", "work", WRITTEN).await;
        origin.approve(item, reviewed).await;
        let opened = origin.opened(1).await.remove(0);
        let branch = opened.branch;
        let pushed = origin.at_origin(&branch).unwrap();
        assert_ne!(pushed, reviewed);
        assert_eq!(origin.shown_at_origin(pushed, "%P"), main.to_string());
        assert_eq!(origin.shown_at_origin(pushed, "%B"), WRITTEN);

        origin.followed(item, &opened.pull_request).await;
        assert_eq!(
            origin.at_origin(&branch),
            Some(pushed),
            "it has the work already"
        );

        let open = |mergeable| PullRequestState::Open {
            mergeable,
            waits_for: OriginWait::Origin,
            auto_merge: false,
        };
        origin
            .forge
            .set_state(&opened.pull_request, open(Mergeable::Conflicting));
        origin.ask_forge();
        origin
            .scene
            .wait_for("the task is open again", |state| {
                state.live_state(item) == Some(TaskState::Open)
            })
            .await;
        origin
            .forge
            .set_state(&opened.pull_request, open(Mergeable::Unknown));
        let rebased = origin.two_commits("rebased");
        origin.submit(item, rebased, "Parse units").await;
        origin.approve(item, rebased).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while origin.at_origin(&branch) == Some(pushed) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the rebase is pushed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let again = origin.at_origin(&branch).unwrap();
        assert_eq!(origin.shown_at_origin(again, "%P"), main.to_string());
        assert_eq!(origin.shown_at_origin(again, "%B"), "Parse units");
        assert_eq!(origin.forge.pull_requests().len(), 1, "no other opens");
    }

    /// Device 1 squashed the work into a commit of its own and opened the pull request, then went
    /// away.
    #[tokio::test]
    async fn another_device_takes_over_a_squashed_pull_request_and_leaves_its_commit() {
        let mut origin =
            AtOrigin::with("landing = \"squash\"\ntask_reference = \"omitted\"\n", "").await;
        let (item, reviewed) = origin.written("Units", "work", WRITTEN).await;
        let actor = origin.scene.daemon_actor();
        origin
            .scene
            .write(1, actor, merge_claimed(item, reviewed))
            .await;
        let checkout = origin.scene.repository.directory();
        let theirs = git_in(
            &checkout,
            &[
                "-c",
                "user.name=Other",
                "-c",
                "user.email=other@example.com",
                "commit-tree",
                &format!("{reviewed}^{{tree}}"),
                "-p",
                "main",
                "-m",
                WRITTEN,
            ],
        );
        let branch = unnamed_branch(item, "Units");
        let (to, refspec) = (
            origin.origin.display().to_string(),
            format!("{theirs}:refs/heads/{branch}"),
        );
        git_in(&checkout, &["push", "--quiet", &to, &refspec]);
        let pull_request =
            wf_vcs::Forge::open(&*origin.forge, &branch, "main", "Units", "").unwrap();
        origin.approve(item, reviewed).await;

        let lease = origin.scene.state().await.lease();
        origin
            .scene
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        origin.followed(item, &pull_request).await;
        assert_eq!(
            origin.at_origin(&branch),
            Some(CommitId::Git(theirs.parse().unwrap()))
        );
        assert_eq!(origin.forge.pull_requests().len(), 1);
    }

    #[tokio::test]
    async fn a_pull_request_opened_before_the_policy_left_tasks_out_goes_on() {
        let mut origin = AtOrigin::with("task_reference = \"omitted\"\n", "").await;
        let (item, reviewed) = origin.written("Units", "work", WRITTEN).await;
        let named = branch_of(item);
        push_branch(&origin.scene.repository.directory(), &origin.origin, &named);
        let pull_request =
            wf_vcs::Forge::open(&*origin.forge, &named, "main", "Units", "").unwrap();
        origin.approve(item, reviewed).await;
        origin.followed(item, &pull_request).await;
        assert_eq!(origin.forge.pull_requests().len(), 1, "no other opens");
        assert_eq!(origin.at_origin(&unnamed_branch(item, "Units")), None);
    }

    #[tokio::test]
    async fn a_trailer_names_the_task_of_a_pull_request_however_it_lands() {
        for landing in ["merge", "commits", "squash"] {
            let keys = format!("landing = \"{landing}\"\ntask_reference = \"trailer\"\n");
            let mut origin = AtOrigin::with(&keys, "").await;
            let (item, reviewed) = origin.written("Units", "work", WRITTEN).await;
            origin.approve(item, reviewed).await;
            let opened = origin.opened(1).await.remove(0);
            let trailer = format!("Task: #{}", HashId::short(&item));
            assert_eq!(opened.branch, branch_of(item), "{landing}");
            assert_eq!(opened.title, "Units", "{landing}");
            let approval = format!("Reviewed commit {reviewed}, approved in wf by ");
            assert!(opened.body.starts_with(&approval), "{}", opened.body);
            assert!(
                opened.body.ends_with(&format!("\n\n{trailer}")),
                "{}",
                opened.body
            );
            let pushed = origin.at_origin(&opened.branch).unwrap();
            if landing == "squash" {
                let message = format!("{WRITTEN}\n\n{trailer}");
                assert_eq!(origin.shown_at_origin(pushed, "%B"), message);
            } else {
                assert_eq!(pushed, reviewed, "{landing}: the agent's own commits");
            }
        }
    }

    #[tokio::test]
    async fn a_pull_request_opened_before_the_policy_asked_for_a_trailer_goes_on() {
        // Opened with "omitted", and with "included".
        for named in [false, true] {
            let mut origin = AtOrigin::with("task_reference = \"trailer\"\n", "").await;
            let (item, reviewed) = origin.written("Units", "work", WRITTEN).await;
            let branch = if named {
                branch_of(item)
            } else {
                unnamed_branch(item, "Units")
            };
            push_branch(
                &origin.scene.repository.directory(),
                &origin.origin,
                &branch,
            );
            let pull_request =
                wf_vcs::Forge::open(&*origin.forge, &branch, "main", "As before", "").unwrap();
            origin.approve(item, reviewed).await;
            origin.followed(item, &pull_request).await;
            let pull_requests = origin.forge.pull_requests();
            assert_eq!(pull_requests.len(), 1, "no other opens");
            assert_eq!(pull_requests[0].title, "As before");
            assert_eq!(origin.at_origin(&branch), Some(reviewed));
        }
    }

    #[tokio::test]
    async fn approved_work_is_pushed_and_its_pull_request_opened_without_the_checks() {
        let failing = "\n[[merge.check]]\nname = \"fails\"\nrun = [\"false\"]\n";
        let mut origin = AtOrigin::with("auto_merge = true\n", failing).await;
        let (item, reviewed) = origin.approved("work").await;

        let opened = origin.opened(1).await;
        let pull_request = &opened[0];
        assert_eq!(pull_request.branch, branch_of(item));
        assert_eq!(pull_request.target, "main");
        assert_eq!(
            pull_request.title,
            format!("#{}: work", HashId::short(&item))
        );
        let founder = origin.scene.fixture.founder.key();
        let handle = origin
            .scene
            .state()
            .await
            .member(&founder)
            .unwrap()
            .handle
            .clone();
        assert!(
            pull_request.body.ends_with(&format!(
                "Reviewed commit {reviewed}, approved in wf by @{handle}."
            )),
            "{}",
            pull_request.body
        );
        // The daemon turns auto-merge on after it opens the pull request and says so.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while !origin.forge.pull_requests()[0].auto_merge {
            assert!(
                tokio::time::Instant::now() < deadline,
                "auto-merge is turned on"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(origin.at_origin(&branch_of(item)), Some(reviewed));
        let url = &pull_request.pull_request.url;
        origin
            .commented(
                item,
                CommentKind::Plain,
                &format!("Opened the pull request {url}"),
            )
            .await;

        let state = origin.scene.state().await;
        assert_eq!(state.live_state(item), Some(TaskState::Review));
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            panic!("the task is live");
        };
        let own = origin.scene.daemon.device();
        assert!(live.merge_claims().any(|claim| claim.device == own));
        assert!(
            origin
                .scene
                .comments(item)
                .await
                .iter()
                .all(|(kind, _)| *kind != CommentKind::CheckFailure),
            "no check runs at the merge"
        );
    }

    #[tokio::test]
    async fn a_pull_request_goes_into_the_target_of_its_task_and_finishes_with_its_merge_there() {
        let mut origin = AtOrigin::new().await;
        let release = origin.scene.commit("release");
        origin
            .scene
            .move_at_origin(&origin.origin, "release", "release");
        let reviewed = origin.scene.commit_on(release, "fix");
        git_in(
            &origin.scene.repository.directory(),
            &[
                "fetch",
                "--quiet",
                &origin.scene.bare().display().to_string(),
                "refs/test/fix:refs/heads/fix",
            ],
        );
        let created = into_target(create("fix"), "release");
        let (item, _) = origin.scene.submitted_as(created, reviewed).await;
        origin.scene.fetch_origin().await;
        assert_eq!(
            origin.scene.follow_target("release").await,
            TargetAt::Tip { at: release },
            "it begins where the origin has it"
        );
        let main = origin.scene.main();
        origin.approve(item, reviewed).await;

        let opened = origin.opened(1).await;
        assert_eq!(opened[0].target, "release");
        assert_eq!(opened[0].branch, branch_of(item));

        // The origin merges by fast forward.
        origin
            .scene
            .move_at_origin(&origin.origin, "fix", "release");
        origin.scene.fetch_origin().await;
        assert_eq!(
            origin.scene.follow_target("release").await,
            TargetAt::Tip { at: reviewed }
        );
        origin.forge.set_state(
            &opened[0].pull_request,
            PullRequestState::Merged { commit: reviewed },
        );
        origin.ask_forge();
        let state = origin
            .scene
            .wait_for("the task is done", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        assert_eq!(state.target_commit(&branch("release")), Some(reviewed));
        assert_eq!(state.target_commit(&main_branch()), Some(main));
        assert_eq!(origin.scene.main(), main);
    }

    #[tokio::test]
    async fn a_merged_pull_request_finishes_the_item_once_the_target_has_its_merge() {
        let mut origin = AtOrigin::new().await;
        let (item, reviewed) = origin.approved("work").await;
        let pull_request = origin.opened(1).await[0].pull_request.clone();

        let merged = origin.merge_at_origin("work").await;
        origin
            .forge
            .set_state(&pull_request, PullRequestState::Merged { commit: merged });
        origin.ask_forge();
        let state = origin
            .scene
            .wait_for("the task is done", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            panic!("the task is live");
        };
        let merges: Vec<_> = live
            .merges()
            .map(|merge| (merge.reviewed, merge.commit))
            .collect();
        assert_eq!(merges, [(reviewed, merged)]);
        assert_eq!(
            state.target_commit(&main_branch()),
            Some(merged),
            "the merge moved nothing itself"
        );
        // The daemon deletes the branch after it moves the task to done.
        origin.removed_at_origin(&branch_of(item)).await;
    }

    #[tokio::test]
    async fn a_conflicting_pull_request_sends_the_work_back_and_goes_on_after_the_rebase() {
        let mut origin = AtOrigin::new().await;
        let (item, _) = origin.approved("work").await;
        let pull_request = origin.opened(1).await[0].pull_request.clone();
        let url = pull_request.url.clone();
        origin
            .commented(item, CommentKind::Plain, "Opened the pull request")
            .await;

        let conflicting = PullRequestState::Open {
            mergeable: Mergeable::Conflicting,
            waits_for: OriginWait::Origin,
            auto_merge: false,
        };
        origin.forge.set_state(&pull_request, conflicting);
        origin.ask_forge();
        origin
            .scene
            .wait_for("the task is open again", |state| {
                state.live_state(item) == Some(TaskState::Open)
            })
            .await;
        origin
            .commented(
                item,
                CommentKind::Plain,
                &format!("The pull request {url} conflicts"),
            )
            .await;

        // The next session rebases and submits; once approved, the same branch is pushed over its
        // last push and the same pull request goes on.
        let mergeable = PullRequestState::Open {
            mergeable: Mergeable::Unknown,
            waits_for: OriginWait::Origin,
            auto_merge: false,
        };
        origin.forge.set_state(&pull_request, mergeable);
        let rebased = origin.scene.commit("rebased");
        let founder = origin.scene.fixture.founder_actor();
        let session = origin
            .scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        let daemon = origin.scene.daemon_actor();
        origin
            .scene
            .write(0, daemon, moved(item, TaskState::Review))
            .await;
        origin
            .scene
            .write(0, founder, submit_session(session, rebased))
            .await;
        origin.approve(item, rebased).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while origin.at_origin(&branch_of(item)) != Some(rebased) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the rebase is pushed"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(origin.forge.pull_requests().len(), 1, "no other opens");
        assert_eq!(origin.said(item, "Opened the pull request").await, 1);
        assert_eq!(
            origin.scene.state().await.live_state(item),
            Some(TaskState::Review)
        );
    }

    #[tokio::test]
    async fn a_pull_request_closed_without_merging_waits_for_the_principal() {
        let mut origin = AtOrigin::new().await;
        let (item, reviewed) = origin.approved("work").await;
        let pull_request = origin.opened(1).await[0].pull_request.clone();

        origin
            .forge
            .set_state(&pull_request, PullRequestState::Closed);
        origin.ask_forge();
        origin
            .commented(item, CommentKind::Blocker, "was closed without merging")
            .await;
        let state = origin.scene.state().await;
        assert_eq!(state.live_state(item), Some(TaskState::Review));
        assert!(
            state.pending_merges().is_empty(),
            "it waits for the principal"
        );
        assert_eq!(origin.at_origin(&branch_of(item)), Some(reviewed));
        assert_eq!(
            origin.forge.pull_requests().len(),
            1,
            "nothing is opened again"
        );
    }

    #[tokio::test]
    async fn an_open_pull_request_shows_in_the_merges_with_what_it_waits_for() {
        let mut origin = AtOrigin::new().await;
        let (item, _) = origin.approved("work").await;
        let pull_request = origin.opened(1).await[0].pull_request.clone();
        let at_origin = |waits_for| {
            vec![MergeProgress {
                item,
                step: MergeStep::AtOrigin {
                    url: pull_request.url.clone(),
                    waits_for,
                    auto_merge: AutoMerge::Off,
                },
            }]
        };
        origin.merges_are(at_origin(OriginWait::Origin)).await;
        let nothing = serde_json::json!([]);
        assert_eq!(origin.scene.announced().await, nothing, "its checks run");

        let review = PullRequestState::Open {
            mergeable: Mergeable::Yes,
            waits_for: OriginWait::Review,
            auto_merge: false,
        };
        origin.forge.set_state(&pull_request, review);
        origin.ask_forge();
        origin.merges_are(at_origin(OriginWait::Review)).await;
        assert_eq!(
            origin.scene.announced().await,
            serde_json::json!([{"at_origin": {
                "item": item,
                "url": pull_request.url,
                "waits_for": "review",
            }}]),
            "the principal is told of the review"
        );

        origin
            .forge
            .set_state(&pull_request, PullRequestState::Closed);
        origin.ask_forge();
        origin.merges_are(Vec::new()).await;
    }

    #[tokio::test]
    async fn auto_merge_the_origin_refuses_waits_and_is_turned_on_once_the_origin_allows_it() {
        let mut origin = AtOrigin::with("auto_merge = true\n", "").await;
        let refused = "GraphQL: Auto merge is not allowed for this repository";
        origin.forge.refuse_auto_merge(Some(refused));
        let (item, _) = origin.approved("work").await;
        let pull_request = origin.opened(1).await[0].pull_request.clone();
        let at_origin = |auto_merge| {
            vec![MergeProgress {
                item,
                step: MergeStep::AtOrigin {
                    url: pull_request.url.clone(),
                    waits_for: OriginWait::Origin,
                    auto_merge,
                },
            }]
        };
        let why = format!("`gh pr merge 1 --auto --merge` failed: {refused}");
        origin
            .merges_are(at_origin(AutoMerge::Refused { why: why.clone() }))
            .await;
        // Asked again, it still refuses: the pull request keeps waiting on the principal.
        origin.ask_forge();
        origin
            .merges_are(at_origin(AutoMerge::Refused { why }))
            .await;
        assert!(!origin.forge.pull_requests()[0].auto_merge);

        origin.forge.refuse_auto_merge(None);
        origin.ask_forge();
        origin.merges_are(at_origin(AutoMerge::On)).await;
        assert!(origin.forge.pull_requests()[0].auto_merge);
    }

    #[tokio::test]
    async fn a_forge_that_cannot_be_asked_is_a_fault_of_the_machine_until_it_can() {
        let mut origin = AtOrigin::new().await;
        origin.approved("work").await;
        origin.opened(1).await;

        origin.forge.set_unreachable(true);
        origin.ask_forge();
        let unusable = origin
            .faults_until(|faults| faults.forge_unusable.is_some())
            .await
            .forge_unusable
            .unwrap();
        assert!(unusable.what.contains("i/o timeout"), "{}", unusable.what);

        origin.forge.set_unreachable(false);
        origin.ask_forge();
        origin
            .faults_until(|faults| faults.forge_unusable.is_none())
            .await;
    }

    /// Device 1 claimed the merge and opened the pull request, then went away: this device takes
    /// over, finds the pull request by its branch, and follows it to its merge.
    #[tokio::test]
    async fn another_device_takes_over_the_pull_request_of_a_device_that_is_gone() {
        let mut origin = AtOrigin::new().await;
        let reviewed = origin.scene.commit("work");
        let (item, _) = origin.scene.submitted(reviewed).await;
        let actor = origin.scene.daemon_actor();
        origin
            .scene
            .write(1, actor, merge_claimed(item, reviewed))
            .await;
        let branch = branch_of(item);
        push_branch(
            &origin.scene.repository.directory(),
            &origin.origin,
            &branch,
        );
        let pull_request =
            wf_vcs::Forge::open(&*origin.forge, &branch, "main", "work", "").unwrap();
        origin.approve(item, reviewed).await;

        let merged = origin.merge_at_origin("work").await;
        origin
            .forge
            .set_state(&pull_request, PullRequestState::Merged { commit: merged });
        let lease = origin.scene.state().await.lease();
        origin
            .scene
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        origin.ask_forge();
        let state = origin
            .scene
            .wait_for("the task is done", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        let Some(TaskEntry::Live(live)) = state.task(item) else {
            panic!("the task is live");
        };
        assert_eq!(live.merges().count(), 1);
        assert_eq!(
            origin.forge.pull_requests().len(),
            1,
            "found, not opened again"
        );
        assert_eq!(origin.said(item, "Opened the pull request").await, 0);
    }

    /// Pushes `branch` of the repository at `checkout` to `origin`, as another device did.
    fn push_branch(checkout: &Path, origin: &Path, branch: &str) {
        let refspec = format!("refs/heads/work:refs/heads/{branch}");
        git_in(
            checkout,
            &["push", "--quiet", &origin.display().to_string(), &refspec],
        );
    }
}
