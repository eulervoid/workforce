//! Keeping the target branches of `<wf>/git` where the log says they are (SPEC §10): the policy's
//! and those of the tasks that are not finished, each on its own. A push of the
//! principal is written as `TargetMoved` onto the tip the log names; the branch follows the end of
//! the chain, forward or, after a move of this device lost a fork, back to the winner; and an item
//! whose merge lost goes back to `review` to be merged again. A branch that shares no history with
//! the tip is none of these: it waits for the principal, who adopts it or puts it back.
//!
//! The chain of the policy's target starts with its first move, as every device begins with the
//! branch. Another target begins with a push that makes the branch on one device, which is written
//! as a move from the pushed commit to itself, so that the others learn where it starts and make
//! it too. A target that is nowhere yet waits for the principal, and its tasks with it.
//!
//! A target left, whose tasks are all finished, still goes to the tip of the log, or the merge that
//! finished the last of them would not reach the other devices. Nothing else is done with it: a
//! push to it is the principal's own, and is written once a task needs the target again.
//!
//! In merge mode `origin` the origin moves the target instead of the principal: a move of its
//! target that goes on from the tip is written as `TargetMoved`, a rewrite waits for the
//! principal, and a push to `wf` is put back and waits until the origin has it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use wf_core::claims::Presence;
use wf_core::event::{Commented, EventBody, TargetMoved};
use wf_core::id::{CommentId, TaskId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey, PrincipalKey};
use wf_core::item::{Merge, TaskState};
use wf_core::policy::BranchName;
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_core::target::TargetUse;
use wf_vcs::{GitCli, VcsError};

use super::origin::followed_origin;
use super::{SessionError, blocking};
use crate::{Daemon, Loaded};

/// How long a start by hand waits for the first fetch of its target from the origin.
const FIRST_FETCH_WAIT: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct TargetBranches {
    /// Where this daemon last saw each target branch of `<wf>/git`. Held while a branch moves and
    /// while the event that says so is written, so that a merge of this daemon is never taken for
    /// a push, nor a push for a merge.
    pub(super) seen: tokio::sync::Mutex<BTreeMap<BranchName, CommitId>>,
    /// Which targets the origin had when each was last fetched; those not fetched yet are not here.
    at_origin: tokio::sync::watch::Sender<BTreeMap<BranchName, FetchedTarget>>,
    /// Notified when a fetch of the origin's targets went through, which may have moved them.
    pub(super) origin_fetched: tokio::sync::Notify,
    /// Notified when the principal's checkout pushed a target, as `wf` says.
    pub(crate) pushed: tokio::sync::Notify,
    /// For the tests: the heads of the log the follower last finished with.
    #[cfg(test)]
    followed: tokio::sync::watch::Sender<BTreeSet<wf_core::id::EventId>>,
}

impl TargetBranches {
    /// What the last fetch of the origin found of `target`; `None` before one.
    fn fetched_target(&self, target: &BranchName) -> Option<FetchedTarget> {
        self.at_origin.borrow().get(target).copied()
    }

    /// Remembers what a fetch of the origin found of the targets it fetched.
    pub(super) fn fetched(&self, found: BTreeMap<BranchName, FetchedTarget>) {
        self.at_origin.send_replace(found);
    }

    /// Completes once a fetch of the origin looked for `target`, whether it has it or not.
    async fn until_fetched(&self, target: &BranchName) {
        let mut at_origin = self.at_origin.subscribe();
        let _ = at_origin.wait_for(|found| found.contains_key(target)).await;
    }
}

/// What the last fetch of a target of the origin found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FetchedTarget {
    AtOrigin,
    NotAtOrigin,
}

/// Whether a target branch of `<wf>/git` is where the log says after a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetAt {
    /// At `at`, the end of the chain, or where it was when the log names no tip yet: a merge may
    /// start on it, and only on it.
    Tip { at: CommitId },
    /// Elsewhere: the tip is still to arrive, or a push was just written and the log has not
    /// settled on it. A merge waits.
    Elsewhere,
    /// Not there yet: the first fetch from the origin, or the commit the log has it at, is still to
    /// come. Nothing of its tasks goes on until then, and the principal has nothing to do.
    Awaited,
    /// At `branch`, which shares no history with `tip`, the tip the log names. No pass changes
    /// that: a merge waits for the principal.
    Unrelated { branch: CommitId, tip: CommitId },
    /// Not there, or in merge mode `origin` not at the origin: nothing of its tasks goes on until
    /// the principal pushes it.
    Missing,
}

/// What a pass does with a target branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Follow {
    /// It is where the log says, at `at`.
    Stays { at: CommitId },
    /// It cannot follow yet: the tip has not arrived.
    Waits,
    /// It shares no history with the tip: rewritten, or not the repository it should be. It stays
    /// where it is until the principal says.
    Unrelated { branch: CommitId, tip: CommitId },
    /// It is nowhere this device can take it from.
    Missing,
    /// It is not here, and the tip of the log is: made there.
    Creates { at: CommitId },
    /// The principal pushed, or in merge mode `origin` the origin moved: write the move. From a
    /// commit to itself, the target begins there.
    Record { commit: CommitId, onto: CommitId },
    /// Forward to the tip, or back to it from a move that lost a fork.
    Moves { from: CommitId, to: CommitId },
    /// In merge mode `origin`, back to the tip from a push of the principal, which only the
    /// origin can move it from.
    PutsBack { push: CommitId, tip: CommitId },
}

/// What moves the targets besides the merges of the workforce, as `[merge] mode` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mover {
    /// `local`: the principal, who pushes to `wf`.
    Principal,
    /// `origin`: the origin, whose targets this device fetches if `fetches`. A push to `wf` is
    /// not taken.
    Origin { fetches: bool },
}

/// What a pass finds of a target of the origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OriginAt {
    /// Not followed: merge mode `local`, a device that does not fetch it, or nothing fetched yet.
    NotFollowed,
    /// The tip it is to be compared with is not here yet.
    Waits,
    /// At the tip of the log or behind it.
    Follows,
    /// At `origin`, which goes on from the tip: a move to write.
    MovedOn { origin: CommitId },
    /// At `origin`, which does not go on from `tip`: rewritten, until the principal adopts it.
    Rewritten { origin: CommitId, tip: CommitId },
}

/// What one pass finds.
struct Pass {
    branch: Option<CommitId>,
    follow: Follow,
    origin: OriginAt,
    /// Whether the push to `wf` that the origin did not have is in the target now, or no longer
    /// waits as merge mode `local` takes pushes again.
    push_landed: bool,
}

/// Which target a branch is, which says how its chain begins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beginning {
    /// The policy's: every device begins with the branch, and the first move starts the chain.
    WithTheWorkforce,
    /// Another one: a move onto itself says where it begins.
    WithItsPush,
}

/// What a pass reads from the log.
struct Reading {
    target: BranchName,
    beginning: Beginning,
    /// Whether a task that is not finished has this target.
    needed: bool,
    /// What the last fetch of the origin found of it, in merge mode `origin` once it was fetched.
    fetched: Option<FetchedTarget>,
    tip: Option<CommitId>,
    /// What [`been_at`] says of the target.
    been_at: BTreeSet<CommitId>,
    principal: Option<PrincipalKey>,
    /// The items whose merge lost a fork that this device sends back, with that merge.
    lost_merges: Vec<(TaskId, Merge)>,
    mover: Mover,
}

fn mover(state: &State, own: DeviceKey) -> Option<Mover> {
    Some(match state.policy()?.policy.merge.mode {
        wf_core::policy::MergeMode::Local => Mover::Principal,
        wf_core::policy::MergeMode::Origin { .. } => Mover::Origin {
            fetches: followed_origin(state, own).is_some(),
        },
    })
}

/// Every commit a move of `target` left or made, on the chain or not. Not where it began on a
/// device: a branch still there, ahead of where another device began it, is a push.
fn been_at(state: &State, target: &BranchName) -> BTreeSet<CommitId> {
    state
        .target_moves(target)
        .filter(|step| step.commit != step.onto)
        .flat_map(|step| [step.commit, step.onto])
        .collect()
}

fn read(
    state: &State,
    target: BranchName,
    fetched: Option<FetchedTarget>,
    own: DeviceKey,
    presence: &Presence,
    now_ms: u64,
) -> Option<Reading> {
    let policy = &state.policy()?.policy;
    let lost_merges = state
        .lost_merges(own, presence, now_ms)
        .into_iter()
        .filter_map(|item| {
            let wf_core::item::TaskEntry::Live(live) = state.task(item)? else {
                return None;
            };
            let lost = live.all_merges().max_by_key(|merge| merge.merged_at())?;
            Some((item, lost.clone()))
        })
        .collect();
    Some(Reading {
        beginning: if policy.merge.target == target {
            Beginning::WithTheWorkforce
        } else {
            Beginning::WithItsPush
        },
        needed: state.is_needed(&target),
        fetched,
        tip: state.target_commit(&target),
        been_at: been_at(state, &target),
        principal: state.principal_of(&own),
        lost_merges,
        mover: mover(state, own)?,
        target,
    })
}

/// Where the branch is, and what to do with it. `waiting_push` is the push to `wf` that waits
/// for the origin, if any.
fn decide(
    git: &GitCli,
    reading: &Reading,
    seen: Option<CommitId>,
    waiting_push: Option<CommitId>,
) -> Result<Pass, VcsError> {
    let branch = match git.branch_head(reading.target.as_str()) {
        Ok(branch) => Some(branch),
        Err(VcsError::NoBranch(_)) => None,
        Err(error) => return Err(error),
    };
    let without_origin = |follow| Pass {
        branch,
        follow,
        origin: OriginAt::Waits,
        push_landed: false,
    };
    let follows_origin = reading.mover == Mover::Origin { fetches: true };
    let begins =
        reading.tip.is_none() && (branch.is_none() || reading.beginning == Beginning::WithItsPush);
    if follows_origin && reading.fetched == Some(FetchedTarget::NotAtOrigin) {
        return Ok(without_origin(Follow::Missing));
    }
    if begins {
        return Ok(without_origin(begin(git, reading, branch)?));
    }
    let Some(branch) = branch else {
        return Ok(without_origin(match reading.tip {
            Some(tip) if git.has_commit(tip)? => Follow::Creates { at: tip },
            Some(_) | None => Follow::Waits,
        }));
    };
    // Where the target is, as far as this device can compare: the tip, once it is here, or the
    // branch while the log names none.
    let here = match reading.tip {
        Some(tip) => git.has_commit(tip)?.then_some(tip),
        None => Some(branch),
    };
    let push_landed = match (reading.mover, waiting_push, here) {
        (Mover::Principal, Some(_), _) => true,
        (Mover::Origin { .. }, Some(push), Some(here)) => git.is_ancestor(push, here)?,
        (_, None, _) | (Mover::Origin { .. }, Some(_), None) => false,
    };
    let origin = match (reading.mover, here) {
        (Mover::Origin { fetches: true }, Some(here)) => {
            origin_at(git, reading.target.as_str(), here)?
        }
        (Mover::Origin { fetches: true }, None) => OriginAt::Waits,
        (Mover::Origin { fetches: false } | Mover::Principal, _) => OriginAt::NotFollowed,
    };
    if let (OriginAt::MovedOn { origin }, Some(here)) = (origin, here) {
        return Ok(Pass {
            branch: Some(branch),
            follow: Follow::Record {
                commit: origin,
                onto: here,
            },
            origin: OriginAt::Follows,
            push_landed,
        });
    }
    let follow = match reading.tip {
        Some(tip) if tip == branch => Follow::Stays { at: tip },
        Some(tip) if !git.has_commit(tip)? => Follow::Waits,
        // A move of the log, or behind its tip: the branch goes to the tip, forward or back.
        Some(tip) if reading.been_at.contains(&branch) || git.is_ancestor(branch, tip)? => {
            Follow::Moves {
                from: branch,
                to: tip,
            }
        }
        Some(tip) if matches!(reading.mover, Mover::Origin { .. }) => {
            Follow::PutsBack { push: branch, tip }
        }
        // A push: from where it forked off the chain, which is the tip when it fast-forwards.
        Some(tip) => match git.merge_base(branch, tip)? {
            Some(onto) => Follow::Record {
                commit: branch,
                onto,
            },
            None => Follow::Unrelated { branch, tip },
        },
        // No move named a tip yet: a push is one from where this daemon last saw the branch. In
        // merge mode `origin` the first move is the origin's.
        None => match (reading.mover, seen) {
            (Mover::Principal, Some(seen))
                if seen != branch && !reading.been_at.contains(&branch) =>
            {
                Follow::Record {
                    commit: branch,
                    onto: seen,
                }
            }
            (Mover::Principal | Mover::Origin { .. }, _) => Follow::Stays { at: branch },
        },
    };
    Ok(Pass {
        branch: Some(branch),
        follow,
        origin,
        push_landed,
    })
}

/// How a target that no move of the log names begins: at the push of the principal that made the
/// `branch`, or in merge mode `origin` where the origin has it.
fn begin(git: &GitCli, reading: &Reading, branch: Option<CommitId>) -> Result<Follow, VcsError> {
    let begins_at = match reading.mover {
        Mover::Principal => branch,
        Mover::Origin { fetches: true } => {
            match (git.origin_branch(reading.target.as_str())?, reading.fetched) {
                (Some(origin), _) => Some(origin),
                (None, None) => return Ok(Follow::Waits),
                (None, Some(_)) => None,
            }
        }
        // The devices that fetch the origin say where it has it.
        Mover::Origin { fetches: false } => None,
    };
    Ok(match begins_at {
        Some(at) => Follow::Record {
            commit: at,
            onto: at,
        },
        None => Follow::Missing,
    })
}

/// Where the origin's target is, as last fetched, against `here`, the target as the log has it.
fn origin_at(git: &GitCli, target: &str, here: CommitId) -> Result<OriginAt, VcsError> {
    Ok(match git.origin_branch(target)? {
        None => OriginAt::NotFollowed,
        Some(origin) if origin == here || git.is_ancestor(origin, here)? => OriginAt::Follows,
        Some(origin) if git.is_ancestor(here, origin)? => OriginAt::MovedOn { origin },
        Some(origin) => OriginAt::Rewritten { origin, tip: here },
    })
}

/// Checks that `commit` rewrites the target at `tip`: it is here, and neither in the history of
/// the tip nor a commit that goes on from it, which is a push.
fn rewrite_of(git: &GitCli, tip: CommitId, commit: CommitId) -> Result<(), SessionError> {
    if !git.has_commit(commit)? {
        return Err(SessionError::UnknownCommit(commit));
    }
    if git.is_ancestor(commit, tip)? {
        return Err(SessionError::InTarget(commit));
    }
    if git.is_ancestor(tip, commit)? {
        return Err(SessionError::AheadOfTarget(commit));
    }
    Ok(())
}

/// What the log says of the targets that a pass acts on. A change of the log that leaves it as it
/// was needs no pass, so that not every event runs git.
#[derive(Default, PartialEq, Eq)]
struct Watched {
    targets: BTreeMap<BranchName, WatchedTarget>,
    lost_merges: Vec<TaskId>,
    mover: Option<Mover>,
}

#[derive(PartialEq, Eq)]
struct WatchedTarget {
    usage: TargetUse,
    beginning: Beginning,
    needed: bool,
    tip: Option<CommitId>,
    moves: usize,
}

impl Watched {
    fn of(state: &State, own: DeviceKey, presence: &Presence, now_ms: u64) -> Self {
        let policy_target = state.policy().map(|policy| &policy.policy.merge.target);
        let targets = state
            .targets()
            .into_iter()
            .map(|(target, usage)| {
                let watched = WatchedTarget {
                    usage,
                    beginning: if policy_target == Some(target) {
                        Beginning::WithTheWorkforce
                    } else {
                        Beginning::WithItsPush
                    },
                    needed: state.is_needed(target),
                    tip: state.target_commit(target),
                    moves: state.target_moves(target).count(),
                };
                (target.clone(), watched)
            })
            .collect();
        Self {
            targets,
            lost_merges: state.lost_merges(own, presence, now_ms),
            mover: mover(state, own),
        }
    }
}

/// What woke the follower.
enum Woke {
    LogChanged,
    CommitsArrived,
    LookForPushes,
    OriginFetched,
    Pushed,
}

/// Follows the targets of a workforce for as long as the daemon runs and its storage does: when
/// what the log says of them changes, when commits arrived, when `wf` pushed one, and when a branch
/// moved, a push that nothing announces. For that it reads the files of the branches every
/// [`Intervals::look_for_pushes`](crate::Intervals), and runs git only when they say one moved.
/// Each target is followed on its own: one that cannot be holds up no other.
pub(crate) async fn run_targets(daemon: Weak<Daemon>, workforce: WorkforceId, loaded: Arc<Loaded>) {
    let Some((mut halted, intervals)) = daemon
        .upgrade()
        .map(|strong| (strong.halted.subscribe(), strong.launch.intervals))
    else {
        return;
    };
    let mut heads = loaded.storage.watch_heads();
    let mut arrived = loaded.commits.arrived.subscribe();
    let mut watched = Watched::default();
    // Each branch as its files said before the last pass that settled it, `None` for one that is
    // missing. A branch whose last pass did not is not here, so that the next look runs one.
    let mut followed_from: BTreeMap<BranchName, Option<CommitId>> = BTreeMap::new();
    // Ticks however often the log changes; the first tick is at once.
    let mut look_for_pushes = tokio::time::interval(intervals.look_for_pushes);
    look_for_pushes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let woke = tokio::select! {
            changed = heads.changed() => {
                if changed.is_err() {
                    return;
                }
                heads.borrow_and_update();
                Woke::LogChanged
            }
            () = async { let _ = halted.wait_for(|halted| *halted).await; } => return,
            _ = arrived.changed() => Woke::CommitsArrived,
            _ = look_for_pushes.tick() => Woke::LookForPushes,
            () = loaded.targets.origin_fetched.notified() => Woke::OriginFetched,
            () = loaded.targets.pushed.notified() => Woke::Pushed,
        };
        let Some(strong) = daemon.upgrade() else {
            return;
        };
        // What the state read below holds at least.
        #[cfg(test)]
        let reading = heads.borrow().clone();
        let own = strong.device();
        let (presence, now_ms) = strong.presence_now();
        let now = strong
            .read(&loaded, move |state| {
                Watched::of(state, own, &presence, now_ms)
            })
            .await
            .unwrap_or_default();
        let targets: BTreeSet<BranchName> = now.targets.keys().cloned().collect();
        let in_use = now
            .targets
            .iter()
            .filter(|(_, says)| says.usage == TargetUse::InUse)
            .map(|(target, _)| target.clone())
            .collect();
        strong.faults.retain_targets(workforce, &in_use);
        followed_from.retain(|target, _| targets.contains(target));
        let branches = branches_from_files(&loaded, targets).await;
        let all_due = match woke {
            Woke::LogChanged | Woke::LookForPushes => false,
            // A tip may be what arrived, the origin may have moved, or the principal pushed.
            Woke::CommitsArrived | Woke::OriginFetched | Woke::Pushed => true,
        } || now.lost_merges != watched.lost_merges
            || now.mover != watched.mover;
        for (target, says) in &now.targets {
            let branch = branches.get(target).copied();
            let moved =
                matches!(woke, Woke::LookForPushes) && followed_from.get(target) != Some(&branch);
            if !all_due && !moved && watched.targets.get(target) == Some(says) {
                continue;
            }
            // Settled: only a change of the branch or of the log changes what a pass finds.
            let settled = match says.usage {
                TargetUse::InUse => {
                    strong
                        .follow_target(workforce, &loaded, target)
                        .await
                        .map(|at| match at {
                            TargetAt::Tip { .. } | TargetAt::Unrelated { .. } => branch.is_some(),
                            TargetAt::Missing => true,
                            TargetAt::Elsewhere | TargetAt::Awaited => false,
                        })
                }
                TargetUse::Left => strong.follow_left_target(workforce, &loaded, target).await,
            }
            .unwrap_or_else(|error| {
                tracing::warn!("could not follow {target}: {}", crate::explain(&error));
                false
            });
            if settled {
                followed_from.insert(target.clone(), branch);
            } else {
                followed_from.remove(target);
            }
        }
        watched = now;
        #[cfg(test)]
        loaded.targets.followed.send_replace(reading);
        drop(strong);
    }
}

/// Where the branches `targets` are, as their files in `<wf>/git` say without git. One is left out
/// when they do not tell, and all are while the repository has not been opened yet.
async fn branches_from_files(
    loaded: &Loaded,
    targets: BTreeSet<BranchName>,
) -> BTreeMap<BranchName, CommitId> {
    let Some(git) = loaded.bare.get().cloned() else {
        return BTreeMap::new();
    };
    tokio::task::spawn_blocking(move || {
        targets
            .into_iter()
            .filter_map(|target| {
                let branch = git.branch_head_from_files(target.as_str())?;
                Some((target, branch))
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

impl Daemon {
    /// One pass over `target`: writes a push of the principal as a move of it, moves the branch to
    /// the end of its chain, and sends the items whose merge lost a fork back to `review`.
    pub(super) async fn follow_target(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        target: &BranchName,
    ) -> Result<TargetAt, SessionError> {
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Ok(TargetAt::Elsewhere);
        };
        let mut seen = loaded.targets.seen.lock().await;
        // A move written in one round is settled by the log in the next, and a target the origin
        // begins with has its branch made in between.
        for _ in 0..3 {
            let Some((pass, reading)) = self
                .look(workforce, loaded, &git, target, &mut seen)
                .await?
            else {
                return Ok(TargetAt::Elsewhere);
            };
            self.send_back_lost_merges(loaded, &reading).await?;
            if self.note_target_faults(workforce, &reading, &pass) {
                // Work that waited for the target starts.
                loaded.commits.arrived.send_replace(());
            }
            match pass.follow {
                Follow::Stays { at } => return Ok(TargetAt::Tip { at }),
                Follow::Waits => {
                    return Ok(match pass.branch {
                        Some(_) => TargetAt::Elsewhere,
                        None => TargetAt::Awaited,
                    });
                }
                Follow::Missing => return Ok(TargetAt::Missing),
                Follow::Creates { at } => {
                    let (git, branch) = (git.clone(), target.clone());
                    blocking(move || git.create_target(branch.as_str(), at)).await??;
                    seen.insert(target.clone(), at);
                    // Work that waited for the target starts.
                    loaded.commits.arrived.send_replace(());
                }
                Follow::Unrelated { branch, tip } => {
                    return Ok(TargetAt::Unrelated { branch, tip });
                }
                Follow::Moves { from, to } => {
                    let (git, branch) = (git.clone(), target.clone());
                    let moved =
                        blocking(move || git.move_target(branch.as_str(), from, to)).await??;
                    if moved {
                        seen.insert(target.clone(), to);
                        return Ok(TargetAt::Tip { at: to });
                    }
                    // Something moved it meanwhile, a push say: the next pass sees it.
                    return Ok(TargetAt::Elsewhere);
                }
                Follow::PutsBack { push, tip } => {
                    let (git, branch) = (git.clone(), target.clone());
                    let moved =
                        blocking(move || git.move_target(branch.as_str(), push, tip)).await??;
                    if !moved {
                        return Ok(TargetAt::Elsewhere);
                    }
                    self.faults
                        .note_push_not_on_origin(workforce, target, push, tip);
                    seen.insert(target.clone(), tip);
                    return Ok(TargetAt::Tip { at: tip });
                }
                Follow::Record { commit, onto } => {
                    let Some(principal) = reading.principal else {
                        return Err(SessionError::NotBound);
                    };
                    self.author(
                        loaded,
                        Actor::Daemon(principal),
                        EventBody::TargetMoved(TargetMoved {
                            target: reading.target.clone(),
                            commit,
                            onto,
                        }),
                    )
                    .await?;
                }
            }
        }
        Ok(TargetAt::Elsewhere)
    }

    /// Waits for the first fetch of `target` from the origin, for at most [`FIRST_FETCH_WAIT`]; not
    /// at all when this device does not fetch it.
    pub(super) async fn await_first_fetch(
        &self,
        loaded: &Loaded,
        target: &BranchName,
    ) -> Result<(), SessionError> {
        let own = self.device();
        let followed = self
            .read(loaded, move |state| followed_origin(state, own))
            .await?;
        if followed.is_some_and(|followed| followed.targets.contains(target)) {
            tokio::select! {
                () = loaded.targets.until_fetched(target) => {}
                () = self.until_halted() => {}
                () = tokio::time::sleep(FIRST_FETCH_WAIT) => {}
            }
        }
        Ok(())
    }

    /// One pass over `target`, which no work goes into any more: makes the branch at the tip of the
    /// log, or moves it there from behind or from a move that lost a fork. A push of the principal
    /// stays as it is. Whether that is done, or waits for the tip to arrive.
    async fn follow_left_target(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        target: &BranchName,
    ) -> Result<bool, SessionError> {
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Ok(false);
        };
        let _seen = loaded.targets.seen.lock().await;
        let of = target.clone();
        let (tip, been_at) = self
            .read(loaded, move |state| {
                (state.target_commit(&of), been_at(state, &of))
            })
            .await?;
        let Some(tip) = tip else {
            return Ok(true);
        };
        let name = target.clone();
        let done = blocking(move || {
            let branch = match git.branch_head(name.as_str()) {
                Ok(branch) => Some(branch),
                Err(VcsError::NoBranch(_)) => None,
                Err(error) => return Err(error),
            };
            match branch {
                Some(branch) if branch == tip => Ok(true),
                Some(_) | None if !git.has_commit(tip)? => Ok(false),
                None => git.create_target(name.as_str(), tip),
                Some(branch) if been_at.contains(&branch) || git.is_ancestor(branch, tip)? => {
                    git.move_target(name.as_str(), branch, tip)
                }
                Some(_) => Ok(true),
            }
        })
        .await??;
        Ok(done)
    }

    /// Remembers what a pass found wrong with the target and the origin, and forgets what it
    /// found right again. Whether the target was missing and is not any more.
    fn note_target_faults(&self, workforce: WorkforceId, reading: &Reading, pass: &Pass) -> bool {
        let target = &reading.target;
        let missing = pass.follow == Follow::Missing;
        if missing && reading.needed {
            self.faults.note_missing_target(workforce, target);
        }
        let found_again =
            (!missing || !reading.needed) && self.faults.target_not_missing(workforce, target);
        match pass.follow {
            Follow::Stays { .. }
            | Follow::Waits
            | Follow::Record { .. }
            | Follow::Moves { .. }
            | Follow::Missing
            | Follow::Creates { .. }
            | Follow::PutsBack { .. } => {
                self.faults.target_followed(workforce, target);
            }
            Follow::Unrelated { branch, tip } => {
                self.faults
                    .note_unrelated_target(workforce, target, branch, tip);
            }
        }
        match pass.origin {
            OriginAt::NotFollowed | OriginAt::Follows | OriginAt::MovedOn { .. } => {
                self.faults.origin_followed(workforce, target);
            }
            OriginAt::Waits => {}
            OriginAt::Rewritten { origin, tip } => {
                self.faults
                    .note_rewritten_origin(workforce, target, origin, tip);
            }
        }
        if pass.push_landed {
            self.faults.push_landed(workforce, target);
        }
        found_again
    }

    /// Reads the log and the branch, and works out what a pass does. `None` without a policy.
    async fn look(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        git: &GitCli,
        target: &BranchName,
        seen: &mut BTreeMap<BranchName, CommitId>,
    ) -> Result<Option<(Pass, Reading)>, SessionError> {
        let own = self.device();
        let (presence, now_ms) = self.presence_now();
        let fetched = loaded.targets.fetched_target(target);
        let of = target.clone();
        let reading = self
            .read(loaded, move |state| {
                read(state, of, fetched, own, &presence, now_ms)
            })
            .await?;
        let Some(reading) = reading else {
            return Ok(None);
        };
        let (pass_git, last) = (git.clone(), seen.get(target).copied());
        let waiting_push = self.faults.push_not_on_origin(workforce, target);
        let (pass, reading) = blocking(move || {
            Ok::<_, VcsError>((decide(&pass_git, &reading, last, waiting_push)?, reading))
        })
        .await??;
        if let Some(branch) = pass.branch {
            seen.insert(target.clone(), branch);
        }
        Ok(Some((pass, reading)))
    }

    /// The principal says that `commit`, a rewrite of `target`, is right: writes it as a move from
    /// the tip. Either the target branch shares no history with the tip and is still at
    /// `commit`, the one they looked at; or it is at the tip, and `commit` is in `<wf>/git` beside
    /// it, rewritten below the tip, where no pass takes it for a push.
    pub(crate) async fn adopt_target(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        target: &BranchName,
        commit: CommitId,
    ) -> Result<(), SessionError> {
        let adopted = target.clone();
        let in_use = self
            .read(loaded, move |state| {
                state.targets_in_use().contains(&adopted)
            })
            .await?;
        if !in_use {
            return Err(SessionError::NotATarget(target.clone()));
        }
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Err(SessionError::TargetMoving);
        };
        let mut seen = loaded.targets.seen.lock().await;
        let Some((pass, reading)) = self
            .look(workforce, loaded, &git, target, &mut seen)
            .await?
        else {
            return Err(SessionError::NoPolicy);
        };
        let onto = match pass.follow {
            Follow::Unrelated { branch, tip } if branch == commit => tip,
            Follow::Unrelated { branch, .. } => {
                return Err(SessionError::TargetElsewhere { branch });
            }
            Follow::Stays { at } => {
                let git = git.clone();
                blocking(move || rewrite_of(&git, at, commit)).await??;
                at
            }
            Follow::Missing => return Err(SessionError::MissingTarget(target.clone())),
            Follow::Waits
            | Follow::Creates { .. }
            | Follow::Record { .. }
            | Follow::Moves { .. }
            | Follow::PutsBack { .. } => {
                return Err(SessionError::TargetMoving);
            }
        };
        let principal = reading.principal.ok_or(SessionError::NotBound)?;
        self.author(
            loaded,
            Actor::Daemon(principal),
            EventBody::TargetMoved(TargetMoved {
                target: reading.target,
                commit,
                onto,
            }),
        )
        .await?;
        drop(seen);
        self.follow_target(workforce, loaded, target).await?;
        Ok(())
    }

    /// Moves each item whose merge lost a fork back to `review`, if this device made it or its
    /// maker is gone, with a comment that says why. There it waits for its merge again, which
    /// runs its checks again.
    async fn send_back_lost_merges(
        &self,
        loaded: &Loaded,
        reading: &Reading,
    ) -> Result<(), SessionError> {
        let Some(principal) = reading.principal else {
            return Ok(());
        };
        for (item, merged) in &reading.lost_merges {
            let text = format!(
                "The merge {} lost: another device moved {} from the same tip first. The work is \
                 not in {} and waits for its merge again, checks included.",
                merged.commit.short(),
                merged.target,
                merged.target
            );
            let comment = self
                .author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Commented(Commented::plain((*item).into(), text)),
                )
                .await?;
            let because = Some(CommentId::from(comment.id()));
            self.move_task(loaded, principal, *item, TaskState::Review, because, None)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wf_core::target::MoveCause;
    use wf_core::testing::*;
    use wf_vcs::testing::git_in;

    use super::super::merge::{Attempt, Claiming, MergeRequest};
    use super::super::testing::Scene;
    use super::*;

    #[tokio::test]
    async fn a_move_of_the_origin_is_written_onto_the_tip_and_the_branch_follows() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let origin = scene.origin_mode(None).await;
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(main), "the origin is at the tip");

        let ahead = scene.repository.work("ahead", "ahead.txt", "x\n");
        scene.move_origin(&origin, "ahead");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(ahead));
        assert_eq!(scene.main(), ahead);
        let state = scene.state().await;
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!(
            (tip.commit, tip.onto, tip.cause),
            (ahead, main, MoveCause::Push)
        );
        scene.follow().await;
        assert_eq!(
            scene.state().await.target_moves(&main_branch()).count(),
            2,
            "written once"
        );
    }

    /// Device 1 saw the move first: this device has nothing to write, and follows.
    #[tokio::test]
    async fn a_move_of_the_origin_another_device_wrote_is_followed_and_not_written_again() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let origin = scene.origin_mode(None).await;
        let ahead = scene.repository.work("ahead", "ahead.txt", "x\n");
        scene.move_origin(&origin, "ahead");
        let actor = scene.daemon_actor();
        scene.write(1, actor, target_moved(ahead, main)).await;
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(ahead));
        assert_eq!(scene.state().await.target_moves(&main_branch()).count(), 2);
    }

    #[tokio::test]
    async fn a_rewritten_origin_is_not_followed_until_it_is_adopted() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let origin = scene.origin_mode(None).await;
        let ahead = scene.repository.work("ahead", "ahead.txt", "x\n");
        scene.move_origin(&origin, "ahead");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(ahead));

        // A force push of a history without `ahead`.
        let rewritten = scene.repository.work("rewritten", "rewritten.txt", "x\n");
        scene.move_origin(&origin, "rewritten");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(ahead), "the target stays");
        assert_eq!(
            scene.state().await.target_commit(&main_branch()),
            Some(ahead)
        );
        let found = scene
            .faults()
            .rewritten_origins
            .pop()
            .expect("the principal is told");
        assert_eq!((found.origin, found.tip), (rewritten, ahead));

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!((tip.commit, tip.onto), (rewritten, ahead));
        assert_eq!(scene.main(), rewritten);
        assert_eq!(scene.faults().rewritten_origins, []);
        assert_ne!(main, rewritten);
    }

    #[tokio::test]
    async fn a_push_to_wf_is_put_back_and_waits_until_the_origin_has_it() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let origin = scene.origin_mode(None).await;
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(main));

        let pushed = scene.commit("pushed");
        scene.push("pushed");
        assert_eq!(scene.follow().await, Some(main));
        assert_eq!(scene.main(), main, "put back");
        let waiting = scene.faults().pushes_not_on_origin.pop().expect("it waits");
        assert_eq!((waiting.commit, waiting.tip), (pushed, main));
        let state = scene.state().await;
        assert_eq!(
            state.target_commit(&main_branch()),
            Some(main),
            "not written"
        );
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());

        // The principal pushes it to the origin.
        scene.move_origin(&origin, "pushed");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(pushed));
        assert_eq!(scene.faults().pushes_not_on_origin, []);
    }

    /// The fetch every device that meets `[merge] requires` runs by itself, at once when the
    /// policy names the origin.
    #[tokio::test]
    async fn an_origin_that_cannot_be_reached_is_one_fault_of_the_machine() {
        let mut scene = Scene::new().await;
        scene.tip_at_main().await;
        let gone = scene.repository.root.path().join("gone.git");
        scene.origin_mode(Some(&gone.display().to_string())).await;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let fault = loop {
            if let Some(fault) = scene.faults().origin_unreachable {
                break fault;
            }
            assert!(tokio::time::Instant::now() < deadline, "the fetch fails");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(fault.what.contains("fetch"), "{}", fault.what);
        assert_eq!(scene.faults().count(), 1);
    }

    #[tokio::test]
    async fn a_push_of_the_principal_is_written_onto_the_tip_the_log_names() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));

        let pushed = scene.commit("pushed");
        scene.push("pushed");
        assert_eq!(scene.follow().await, Some(pushed));
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(pushed));
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!(
            (tip.onto, tip.cause, tip.device),
            (main, MoveCause::Push, scene.fixture.devices[0].key())
        );
        // Written once.
        scene.follow().await;
        assert_eq!(scene.state().await.target_moves(&main_branch()).count(), 2);
    }

    /// Waits until the follower finished with the log as it is now.
    async fn followed(scene: &Scene) {
        let now = scene.loaded.storage.watch_heads().borrow().clone();
        let mut followed = scene.loaded.targets.followed.subscribe();
        followed
            .wait_for(|followed| *followed == now)
            .await
            .unwrap();
    }

    /// Waits until the follower finished with the log as it is now, then pushes a commit to the
    /// target and returns it.
    async fn push_once_followed(scene: &Scene) -> CommitId {
        followed(scene).await;
        let pushed = scene.commit("pushed");
        scene.push("pushed");
        pushed
    }

    /// Waits until the log names `pushed` as the tip; a deadline bounds the wait.
    async fn written(scene: &Scene, pushed: CommitId) {
        let mut heads = scene.loaded.storage.watch_heads();
        let written = async {
            while scene.state().await.target_commit(&main_branch()) != Some(pushed) {
                heads.changed().await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(20), written)
            .await
            .expect("the push is written");
    }

    /// Nothing wakes the follower for a push: it reads the branch now and then, and writes it.
    #[tokio::test]
    async fn the_follower_sees_a_push_by_itself() {
        let mut scene = Scene::looking(crate::Intervals {
            look_for_pushes: Duration::from_millis(50),
            ..crate::Intervals::default()
        })
        .await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let pushed = push_once_followed(&scene).await;

        written(&scene, pushed).await;
        assert_eq!(
            scene.state().await.target_tip(&main_branch()).unwrap().onto,
            main
        );
    }

    /// A push `wf` tells of is written at once, long before the follower would look for it.
    #[tokio::test]
    async fn the_follower_writes_a_push_it_is_told_of() {
        let mut scene = Scene::looking(crate::Intervals {
            look_for_pushes: Duration::from_secs(3600),
            ..crate::Intervals::default()
        })
        .await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let pushed = push_once_followed(&scene).await;

        scene.loaded.targets.pushed.notify_one();
        written(&scene, pushed).await;
        assert_eq!(
            scene.state().await.target_tip(&main_branch()).unwrap().onto,
            main
        );
    }

    #[tokio::test]
    async fn a_target_rewritten_past_the_tip_stays_there_and_is_reported_once() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let rewritten = scene.rewrite();

        let pass = scene.follow_target("main").await;
        assert_eq!(
            pass,
            TargetAt::Unrelated {
                branch: rewritten,
                tip: main
            }
        );
        let found = scene.unrelated().expect("the daemon keeps it");
        assert_eq!((found.branch, found.tip), (rewritten, main));
        assert_eq!(scene.main(), rewritten, "the branch is not put back");
        assert_eq!(
            scene.state().await.target_commit(&main_branch()),
            Some(main),
            "nothing written"
        );

        assert_eq!(scene.follow().await, None);
        assert_eq!(
            scene.unrelated(),
            Some(found),
            "the same one, not a new one"
        );
    }

    #[tokio::test]
    async fn a_target_put_back_at_the_tip_is_no_longer_unrelated() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        scene.rewrite();
        assert_eq!(scene.follow().await, None);

        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/main", &main.to_string()],
        );
        assert_eq!(scene.follow().await, Some(main));
        assert_eq!(scene.unrelated(), None);
    }

    #[tokio::test]
    async fn an_adopted_rewrite_is_written_onto_the_tip_and_the_chain_goes_on_from_it() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let rewritten = scene.rewrite();
        assert_eq!(scene.follow().await, None);

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(rewritten));
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!((tip.onto, tip.cause), (main, MoveCause::Push));
        assert_eq!(scene.unrelated(), None);
        assert_eq!(scene.follow().await, Some(rewritten));
        assert_eq!(
            scene.state().await.target_moves(&main_branch()).count(),
            2,
            "written once"
        );
    }

    #[tokio::test]
    async fn only_a_rewrite_of_the_target_can_be_adopted() {
        let mut scene = Scene::new().await;
        let pushed = scene.pushed_on_main().await;
        let main = scene.repository.main();
        match scene.adopt(pushed).await {
            Err(SessionError::InTarget(commit)) => assert_eq!(commit, pushed),
            other => panic!("{other:?}"),
        }
        match scene.adopt(main).await {
            Err(SessionError::InTarget(commit)) => assert_eq!(commit, main),
            other => panic!("{other:?}"),
        }
        let ahead = scene.commit_on(pushed, "ahead");
        match scene.adopt(ahead).await {
            Err(SessionError::AheadOfTarget(commit)) => assert_eq!(commit, ahead),
            other => panic!("{other:?}"),
        }
        let missing = CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap());
        match scene.adopt(missing).await {
            Err(SessionError::UnknownCommit(commit)) => assert_eq!(commit, missing),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            scene.state().await.target_commit(&main_branch()),
            Some(pushed)
        );
    }

    #[tokio::test]
    async fn while_the_target_is_unrelated_only_the_commit_it_is_at_can_be_adopted() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let rewritten = scene.rewrite();
        let another = scene.commit("another");
        match scene.adopt(another).await {
            Err(SessionError::TargetElsewhere { branch }) => assert_eq!(branch, rewritten),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            scene.state().await.target_commit(&main_branch()),
            Some(main)
        );
    }

    /// The case that asked for it: the last commits rewritten, the older history kept, pushed to
    /// another branch of `wf` and adopted from there. The branch shows the rewrite only once the
    /// log names it, so no pass takes it for a push.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rewrite_below_the_tip_is_adopted_and_the_next_merge_lands_on_it() {
        let mut scene = Scene::new().await;
        let pushed = scene.pushed_on_main().await;
        let rewritten = scene.rewritten_below();
        assert_eq!(
            scene.follow().await,
            Some(pushed),
            "beside the target, it waits"
        );

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(rewritten));
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!((tip.onto, tip.cause), (pushed, MoveCause::Push));
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());
        assert_eq!(scene.main(), rewritten);
        assert_eq!(scene.follow().await, Some(rewritten));

        let reviewed = scene.commit_on(rewritten, "reviewed");
        let (item, _) = scene.submitted(reviewed).await;
        let state = scene
            .wait_for("the dispatcher merges it", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (rewritten, MoveCause::Merge { task: item }),
            "the merge went onto the rewrite"
        );
        assert_eq!(scene.main(), tip.commit);
    }

    /// Written to the target directly, a rewrite below the tip is a push forked off the chain, as
    /// a push that lost a race is: it loses, and waits as a lost push. Its commit stays in
    /// `<wf>/git`, so the principal adopts it from there.
    #[tokio::test]
    async fn a_rewrite_below_the_tip_written_to_the_target_is_a_lost_push_until_adopted() {
        let mut scene = Scene::new().await;
        let pushed = scene.pushed_on_main().await;
        let rewritten = scene.rewritten_below();
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/main", &rewritten.to_string()],
        );
        scene.follow().await;
        assert_eq!(scene.follow().await, Some(pushed), "the branch goes back");
        let lost = |state: &State| -> Vec<CommitId> {
            state
                .lost_pushes(scene.fixture.founder.key())
                .iter()
                .map(|push| push.commit)
                .collect()
        };
        assert_eq!(lost(&scene.state().await), [rewritten]);
        let announced = scene.announced().await;
        assert!(announced[0]["lost_push"].is_object(), "{announced}");

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(rewritten));
        assert_eq!(state.target_tip(&main_branch()).unwrap().onto, pushed);
        assert!(lost(&state).is_empty());
        assert_eq!(scene.announced().await, serde_json::json!([]));
        assert_eq!(scene.main(), rewritten);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_on_the_history_a_rewrite_below_the_tip_replaced_goes_back_to_a_session() {
        let mut scene = Scene::new().await;
        let pushed = scene.pushed_on_main().await;
        let reviewed = scene.commit_on(pushed, "reviewed");
        let rewritten = scene.rewritten_below();
        scene.adopt(rewritten).await.unwrap();

        let (item, _) = scene.submitted(reviewed).await;
        let state = scene
            .wait_for("the dispatcher sends it back", |state| {
                state.live_state(item) == Some(TaskState::Open)
            })
            .await;
        let Some(wf_core::item::TaskEntry::Live(live)) = state.task(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merges().count(), 0);
        assert_eq!(live.item().comments().len(), 1, "it says why");
        assert_eq!(
            state.target_commit(&main_branch()),
            Some(rewritten),
            "the old history stays out"
        );
        assert_eq!(scene.main(), rewritten);
    }

    /// The other device has the old history: its branch goes to the rewrite by compare-and-swap,
    /// like any tip, and nothing there asks the principal again.
    #[tokio::test]
    async fn a_device_on_the_old_tip_follows_a_rewrite_adopted_elsewhere() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let rewritten = scene.rewritten();
        let actor = scene.daemon_actor();
        scene.write(1, actor, target_moved(rewritten, main)).await;

        assert_eq!(scene.follow().await, Some(rewritten));
        assert_eq!(scene.main(), rewritten);
        assert_eq!(scene.unrelated(), None);
        assert_eq!(scene.state().await.target_moves(&main_branch()).count(), 2);
    }

    #[tokio::test]
    async fn a_device_behind_the_old_tip_follows_a_rewrite_adopted_elsewhere() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        // Where the first move of the log started, which no move made.
        scene.fetch("before", "refs/heads/main");
        let rewritten = scene.rewritten();
        let actor = scene.daemon_actor();
        scene.write(1, actor, target_moved(rewritten, main)).await;

        assert_eq!(scene.follow().await, Some(rewritten));
        assert_eq!(scene.main(), rewritten);
    }

    /// A merge of another device that crossed the rewrite wins or loses like any fork. When it
    /// wins, the branch goes back to the old history, and the push that lost says so.
    #[tokio::test]
    async fn an_adopted_rewrite_that_lost_a_fork_is_a_lost_push() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let winner = scene.commit("winner");
        let apart = scene.written_apart(&scene.state().await, target_moved(winner, main));
        let rewritten = scene.rewrite();
        scene.adopt(rewritten).await.unwrap();

        scene.receive(apart).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(scene.main(), winner);
        let lost: Vec<_> = scene
            .state()
            .await
            .lost_pushes(scene.fixture.founder.key())
            .iter()
            .map(|push| push.commit)
            .collect();
        assert_eq!(lost, [rewritten]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_merge_on_an_unrelated_target_claims_nothing_and_starts_once_it_is_adopted() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let rewritten = scene.rewrite();
        let bare = scene.bare();
        // Submitted on the rewritten history, as the sessions after the rewrite are.
        let reviewed = git_in(
            &bare,
            &[
                "-c",
                "user.name=agent",
                "-c",
                "user.email=agent@example.com",
                "commit-tree",
                "main^{tree}",
                "-p",
                "main",
                "-m",
                "work",
            ],
        );
        git_in(&bare, &["update-ref", "refs/test/reviewed", &reviewed]);
        let reviewed = CommitId::Git(reviewed.parse().unwrap());
        let (item, session) = scene.submitted(reviewed).await;

        scene
            .daemon
            .merge_task(
                scene.fixture.workforce(),
                &scene.loaded,
                MergeRequest {
                    item,
                    commit: reviewed,
                    because: None,
                    attempt: Attempt::First { session },
                },
            )
            .await
            .unwrap();
        let state = scene.state().await;
        let Some(wf_core::item::TaskEntry::Live(live)) = state.task(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merge_claims().count(), 0, "a merge that cannot start");
        assert_eq!(live.state(), TaskState::Review);
        assert_eq!(
            live.item().comments().len(),
            1,
            "the session that did the work hears"
        );
        assert_eq!(state.target_commit(&main_branch()), Some(main));

        scene.adopt(rewritten).await.unwrap();
        let state = scene
            .wait_for("the dispatcher merges it", |state| {
                state.live_state(item) == Some(TaskState::Done)
            })
            .await;
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (rewritten, MoveCause::Merge { task: item }),
            "the merge went onto the rewrite"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_on_the_old_history_goes_back_to_a_session_once_the_rewrite_is_adopted() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let reviewed = scene.commit("reviewed");
        let rewritten = scene.rewrite();
        assert_eq!(scene.follow().await, None);
        scene.adopt(rewritten).await.unwrap();

        let (item, _) = scene.submitted(reviewed).await;
        let state = scene
            .wait_for("the dispatcher sends it back", |state| {
                state.live_state(item) == Some(TaskState::Open)
            })
            .await;
        let Some(wf_core::item::TaskEntry::Live(live)) = state.task(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merges().count(), 0);
        assert_eq!(live.item().comments().len(), 1, "it says why");
        let comment = *live.item().comments().keys().next().unwrap();
        let said = scene
            .loaded
            .storage
            .with(move |replica| {
                wf_store::EventStore::event(replica.store(), &wf_core::id::EventId::from(comment))
                    .unwrap()
                    .unwrap()
            })
            .await
            .unwrap();
        let EventBody::Commented(said) = said.content.body else {
            panic!("a comment");
        };
        assert!(
            said.text
                .contains(&format!("`git rebase --onto {rewritten} ")),
            "an agent repository has no ref for the target: {}",
            said.text
        );
        assert_eq!(state.target_commit(&main_branch()), Some(rewritten));
        assert_ne!(main, rewritten);
    }

    #[tokio::test]
    async fn the_branch_follows_the_tip_once_its_commit_is_here() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let ahead = scene.repository.work("ahead", "ahead.txt", "x\n");
        let actor = scene.daemon_actor();
        scene.write(1, actor, target_moved(ahead, main)).await;
        assert_eq!(scene.follow().await, None, "not here yet");
        assert_eq!(scene.main(), main);

        scene.fetch("ahead", "refs/test/ahead");
        assert_eq!(scene.follow().await, Some(ahead));
        assert_eq!(scene.main(), ahead);
    }

    #[tokio::test]
    async fn a_push_that_lost_a_fork_is_reset_to_the_winner() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let winner = scene.commit("winner");
        let apart = scene.written_apart(&scene.state().await, target_moved(winner, main));

        scene.commit("pushed");
        scene.push("pushed");
        scene.follow().await;
        scene.receive(apart.clone()).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(scene.main(), winner);
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(winner));
        let lost: Vec<_> = state
            .lost_moves(scene.fixture.devices[0].key())
            .map(|step| step.cause)
            .collect();
        assert_eq!(lost, vec![MoveCause::Push]);
    }

    /// The principal pushes after the merge found the target at the tip, and before it reads the
    /// target to merge onto, while nothing wakes the follower to write the push down.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_push_just_before_a_merge_is_written_and_the_merge_goes_onto_it() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let pushed = scene.repository.work("pushed", "pushed.txt", "x\n");
        let (source, bare) = (scene.repository.directory().to_path_buf(), scene.bare());
        let loaded = Arc::clone(&scene.loaded);
        *scene.daemon.before_merge_tree.lock().unwrap() = Some(Box::new(move || {
            // The follower's pass for the last write ends first.
            let heads = loaded.storage.watch_heads().borrow().clone();
            let mut followed = loaded.targets.followed.subscribe();
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    followed
                        .wait_for(|followed| *followed == heads)
                        .await
                        .unwrap();
                })
            });
            let source = source.display().to_string();
            git_in(
                &bare,
                &["fetch", "--quiet", &source, "+pushed:refs/heads/main"],
            );
        }));

        let founder = scene.fixture.founder_actor();
        scene.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = scene
            .write(0, founder.clone(), create("work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        let daemon = scene.daemon_actor();
        scene
            .write(0, daemon.clone(), moved(item, TaskState::Review))
            .await;
        let reviewed = scene.commit("reviewed");
        // Claimed already, so that the merge writes nothing before it reads the target.
        let daemon = scene.daemon_actor();
        scene.write(0, daemon, merge_claimed(item, reviewed)).await;
        scene
            .write(0, founder, submit_session(session, reviewed))
            .await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let state = loop {
            let state = scene.state().await;
            if state.live_state(item) == Some(TaskState::Done) {
                break state;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the dispatcher merges it"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let steps: Vec<_> = state
            .target_moves(&main_branch())
            .map(|step| (step.onto, step.cause))
            .collect();
        assert!(
            steps.contains(&(main, MoveCause::Push)),
            "the push is written"
        );
        let tip = state.target_tip(&main_branch()).unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (pushed, MoveCause::Merge { task: item }),
            "the merge went onto the push"
        );
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());
        assert_eq!(scene.main(), tip.commit);
    }

    #[tokio::test]
    async fn an_item_whose_merge_lost_a_fork_goes_back_to_review() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = scene
            .write(0, founder.clone(), create("work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        let daemon = scene.daemon_actor();
        scene
            .write(0, daemon.clone(), moved(item, TaskState::Review))
            .await;
        // Not here, so that the dispatcher does not merge it again behind the test's back.
        let reviewed = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
        scene
            .write(0, founder.clone(), submit_session(session, reviewed))
            .await;
        let winner = scene.commit("winner");
        let apart = scene.written_apart(&scene.state().await, target_moved(winner, main));

        // This device merged it, as the merge task does: holding the branch until it is written.
        let merge = scene.commit("merge");
        let loaded = Arc::clone(&scene.loaded);
        let mut seen = loaded.targets.seen.lock().await;
        scene.push("merge");
        let daemon = scene.daemon_actor();
        scene
            .write(0, daemon, merged_onto(item, reviewed, merge, main))
            .await;
        seen.insert(main_branch(), merge);
        drop(seen);
        scene.write(0, founder, moved(item, TaskState::Done)).await;
        assert_eq!(scene.follow().await, Some(merge));
        assert_eq!(scene.state().await.live_state(item), Some(TaskState::Done));

        scene.receive(apart).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(scene.main(), winner);
        let state = scene.state().await;
        assert_eq!(state.live_state(item), Some(TaskState::Review));
        let own = scene.fixture.devices[0].key();
        let (presence, now_ms) = scene.daemon.presence_now();
        assert!(state.lost_merges(own, &presence, now_ms).is_empty());
        assert!(
            state
                .pending_merges()
                .iter()
                .any(|pending| pending.item == item && pending.commit == reviewed)
        );
    }

    #[tokio::test]
    async fn a_lost_merge_of_a_device_that_is_gone_goes_back_to_review_here() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = scene
            .write(0, founder.clone(), create("work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        let daemon = scene.daemon_actor();
        scene
            .write(0, daemon.clone(), moved(item, TaskState::Review))
            .await;
        let reviewed = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
        scene
            .write(0, founder.clone(), submit_session(session, reviewed))
            .await;
        let winner = scene.commit("winner");
        let apart = scene.written_apart(&scene.state().await, target_moved(winner, main));
        // Device 1 merged it onto the same tip later, and was not heard from since.
        let lost = CommitId::Git("33221100ffeeddccbbaa99887766554433221100".parse().unwrap());
        let daemon = scene.daemon_actor();
        scene
            .write(1, daemon, merged_onto(item, reviewed, lost, main))
            .await;
        scene.write(1, founder, moved(item, TaskState::Done)).await;
        scene.receive(apart).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(
            scene.state().await.live_state(item),
            Some(TaskState::Done),
            "device 1 may still send it back itself"
        );

        let lease = scene.state().await.lease();
        scene
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(
            scene.state().await.live_state(item),
            Some(TaskState::Review)
        );
    }

    /// Device 1 merged after this device last saw it, and the principal removed it before that
    /// merge was known: the branch, which followed the merge, goes back, and nobody takes the
    /// merge for a push.
    #[tokio::test]
    async fn the_branch_goes_back_from_a_void_merge_of_a_removed_device() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        // Not here, so that the dispatcher does not merge it again behind the test's back.
        let reviewed = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
        let (item, _) = scene.submitted(reviewed).await;
        let before = scene.state().await;

        let merge = scene.commit("merge");
        scene.fetch("merge", "refs/test/merge");
        let daemon = scene.daemon_actor();
        scene
            .write(1, daemon.clone(), merged_onto(item, reviewed, merge, main))
            .await;
        scene.write(1, daemon, moved(item, TaskState::Done)).await;
        assert_eq!(scene.follow().await, Some(merge));

        let lost = scene.fixture.devices[1].key();
        let removed = scene.fixture.remove_device(0, lost);
        let removal = scene.fixture.author(&before, 0, scene.clock + 1, removed);
        scene.receive(removal).await;
        assert_eq!(scene.follow().await, Some(main));
        assert_eq!(scene.main(), main);
        let state = scene.state().await;
        assert_eq!(state.target_commit(&main_branch()), Some(main));
        assert_eq!(state.live_state(item), Some(TaskState::Review));
        assert!(
            state
                .pending_merges()
                .iter()
                .any(|pending| pending.item == item && pending.commit == reviewed)
        );
    }

    fn into_release(title: &str) -> EventBody {
        into_target(create(title), "release")
    }

    fn missing(scene: &Scene) -> Vec<BranchName> {
        let faults = scene.faults();
        faults
            .missing_targets
            .into_iter()
            .map(|missing| missing.target)
            .collect()
    }

    /// The principal pushes `branch` of the repository to `release`.
    fn push_release(scene: &Scene, branch: &str) {
        scene.fetch(branch, "refs/heads/release");
    }

    #[tokio::test]
    async fn a_target_begins_with_the_push_that_makes_it_and_later_pushes_go_on_from_there() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        assert_eq!(scene.follow_target("release").await, TargetAt::Missing);
        assert_eq!(missing(&scene), [], "no task needs it");
        scene.write(0, founder, into_release("fix")).await;
        assert_eq!(scene.follow_target("release").await, TargetAt::Missing);
        assert_eq!(missing(&scene), [branch("release")]);

        let first = scene.commit("first");
        push_release(&scene, "first");
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: first }
        );
        assert_eq!(missing(&scene), []);
        let second = scene.commit_on(first, "second");
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/release", &second.to_string()],
        );
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: second }
        );
        let state = scene.state().await;
        let steps: Vec<_> = state
            .target_moves(&branch("release"))
            .map(|step| (step.onto, step.commit))
            .collect();
        assert_eq!(steps.len(), 2);
        assert!(steps.contains(&(first, first)), "it began there");
        assert!(steps.contains(&(first, second)));
        assert_eq!(state.target_commit(&main_branch()), Some(main));
        assert_eq!(scene.main(), main, "the other target stays");
    }

    /// The follower itself finds the push, also of a target that had no branch when it last looked.
    #[tokio::test]
    async fn the_follower_sees_the_push_that_makes_a_target() {
        let mut scene = Scene::looking(crate::Intervals {
            look_for_pushes: Duration::from_millis(50),
            ..crate::Intervals::default()
        })
        .await;
        scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("fix")).await;
        let first = scene.commit("first");
        push_release(&scene, "first");
        scene
            .wait_for("the push is written", |state| {
                state.target_commit(&branch("release")) == Some(first)
            })
            .await;
    }

    #[tokio::test]
    async fn a_target_another_device_began_is_made_here_once_its_commit_arrives() {
        let mut scene = Scene::new().await;
        scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("fix")).await;
        let first = scene.repository.work("first", "first.txt", "x\n");
        let actor = scene.daemon_actor();
        let began = into_target(target_moved(first, first), "release");
        scene.write(1, actor, began).await;
        assert_eq!(scene.follow_target("release").await, TargetAt::Awaited);
        assert_eq!(missing(&scene), [], "it is on its way");

        scene.fetch("first", "refs/test/first");
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: first }
        );
        assert_eq!(scene.head("release"), Some(first));
    }

    /// A log in which device 1 wrote the last merge into `release` and finished its only task,
    /// while `release` of this device is still at `first`, where it began. The follower looks
    /// often, and has not got the merge, which is on the branch `first` of the repository.
    async fn last_merge_elsewhere() -> (Scene, CommitId, CommitId) {
        let mut scene = Scene::looking(crate::Intervals {
            look_for_pushes: Duration::from_millis(50),
            ..crate::Intervals::default()
        })
        .await;
        scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        let fix: TaskId = scene
            .write(0, founder, into_release("fix"))
            .await
            .id()
            .into();
        let first = scene.commit("first");
        push_release(&scene, "first");
        scene
            .wait_for("the push is written", |state| {
                state.target_commit(&branch("release")) == Some(first)
            })
            .await;
        let worktree = scene.repository.worktree_path("first");
        scene.repository.write(&worktree, "merge.txt", "x\n");
        let merge = scene.repository.commit(&worktree, "merge");
        let daemon = scene.daemon_actor();
        let last = into_target(merged_onto(fix, merge, merge, first), "release");
        scene.write(1, daemon.clone(), last).await;
        scene.write(1, daemon, moved(fix, TaskState::Done)).await;
        assert_eq!(
            scene.state().await.targets()[&branch("release")],
            TargetUse::Left
        );
        // No pass from when the task was not done is still under way.
        followed(&scene).await;
        (scene, first, merge)
    }

    /// Waits until `release` of `<wf>/git` is at `commit`.
    async fn release_reaches(scene: &Scene, commit: CommitId) {
        scene
            .wait_for("release goes to the tip", |_| {
                scene.head("release") == Some(commit)
            })
            .await;
    }

    #[tokio::test]
    async fn the_merge_that_finishes_the_last_task_of_a_target_reaches_the_other_devices() {
        let (scene, first, merge) = last_merge_elsewhere().await;
        assert_eq!(scene.head("release"), Some(first), "it is on its way");
        scene.fetch("first", "refs/test/merge");
        release_reaches(&scene, merge).await;
    }

    /// The device was away for as long as there was work for the target.
    #[tokio::test]
    async fn a_target_left_before_this_device_had_it_is_made_here() {
        let (scene, _, merge) = last_merge_elsewhere().await;
        git_in(&scene.bare(), &["update-ref", "-d", "refs/heads/release"]);
        scene.fetch("first", "refs/test/merge");
        release_reaches(&scene, merge).await;
    }

    #[tokio::test]
    async fn a_push_to_a_target_left_stays_and_is_written_once_a_task_needs_it() {
        let (mut scene, _, merge) = last_merge_elsewhere().await;
        scene.fetch("first", "refs/test/merge");
        release_reaches(&scene, merge).await;
        let pushed = scene.commit_on(merge, "pushed");
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/release", &pushed.to_string()],
        );
        let settled = scene
            .daemon
            .follow_left_target(scene.fixture.workforce(), &scene.loaded, &branch("release"))
            .await
            .unwrap();
        assert!(settled);
        assert_eq!(scene.head("release"), Some(pushed));
        assert_eq!(
            scene.state().await.target_commit(&branch("release")),
            Some(merge)
        );

        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("another fix")).await;
        let state = scene
            .wait_for("the push is written", |state| {
                state.target_commit(&branch("release")) == Some(pushed)
            })
            .await;
        assert_eq!(state.target_tip(&branch("release")).unwrap().onto, merge);
    }

    /// Both devices had the branch before a task needed it, and this one is ahead.
    #[tokio::test]
    async fn a_branch_ahead_of_where_another_device_began_the_target_is_a_push() {
        let mut scene = Scene::new().await;
        scene.tip_at_main().await;
        let first = scene.commit("first");
        let ahead = scene.commit_on(first, "ahead");
        let apart = scene.written_apart(
            &scene.state().await,
            into_target(target_moved(first, first), "release"),
        );
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/release", &ahead.to_string()],
        );
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("fix")).await;
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: ahead }
        );
        scene.receive(apart).await;
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: ahead }
        );
        let state = scene.state().await;
        assert_eq!(state.target_commit(&branch("release")), Some(ahead));
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_target_holds_back_only_the_merges_into_it() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let fix = scene.commit("fix");
        let (held, _) = scene.submitted_as(into_release("fix"), fix).await;
        let work = scene.commit("work");
        let (merged, _) = scene.submitted(work).await;
        let state = scene
            .wait_for("the work into main merges", |state| {
                state.live_state(merged) == Some(TaskState::Done)
            })
            .await;
        assert_eq!(state.live_state(held), Some(TaskState::Review));
        assert_eq!(missing(&scene), [branch("release")]);
        let merged_main = scene.main();

        // Told of the push, as nothing else happens in the log.
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/release", &main.to_string()],
        );
        scene.loaded.targets.pushed.notify_one();
        let state = scene
            .wait_for("the work into release merges", |state| {
                state.live_state(held) == Some(TaskState::Done)
            })
            .await;
        let tip = state.target_tip(&branch("release")).unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (main, MoveCause::Merge { task: held })
        );
        assert_eq!(scene.head("release"), Some(tip.commit));
        assert_eq!(scene.main(), merged_main, "main stays");
        assert_eq!(state.target_commit(&main_branch()), Some(merged_main));
        assert_eq!(missing(&scene), []);
    }

    #[tokio::test]
    async fn a_rewrite_of_one_target_is_adopted_for_it_alone() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("fix")).await;
        let first = scene.commit("first");
        push_release(&scene, "first");
        scene.follow_target("release").await;
        let rewritten = scene.rewritten();
        git_in(
            &scene.bare(),
            &["update-ref", "refs/heads/release", &rewritten.to_string()],
        );
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Unrelated {
                branch: rewritten,
                tip: first
            }
        );
        assert_eq!(scene.follow().await, Some(main), "merges into main go on");
        assert_eq!(scene.unrelated().unwrap().target, branch("release"));

        let adopt = |target: &str| {
            let target = branch(target);
            let (daemon, loaded) = (Arc::clone(&scene.daemon), Arc::clone(&scene.loaded));
            let workforce = scene.fixture.workforce();
            async move {
                daemon
                    .adopt_target(workforce, &loaded, &target, rewritten)
                    .await
            }
        };
        assert!(matches!(
            adopt("no-target").await,
            Err(SessionError::NotATarget(_))
        ));
        adopt("release").await.unwrap();
        let state = scene.state().await;
        assert_eq!(state.target_commit(&branch("release")), Some(rewritten));
        assert_eq!(state.target_commit(&main_branch()), Some(main));
        assert_eq!(scene.unrelated(), None);
    }

    #[tokio::test]
    async fn each_target_of_the_origin_is_fetched_and_one_it_lacks_is_missing() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        let origin = scene.origin_mode(None).await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder, into_release("fix")).await;
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(main));
        assert_eq!(scene.follow_target("release").await, TargetAt::Missing);
        assert_eq!(missing(&scene), [branch("release")]);

        let first = scene.repository.work("first", "first.txt", "x\n");
        scene.move_at_origin(&origin, "first", "release");
        scene.fetch_origin().await;
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: first }
        );
        assert_eq!(scene.head("release"), Some(first));
        assert_eq!(missing(&scene), []);

        let main_ahead = scene.repository.work("ahead", "ahead.txt", "x\n");
        scene.move_origin(&origin, "ahead");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(main_ahead));
        assert_eq!(
            scene.follow_target("release").await,
            TargetAt::Tip { at: first }
        );
    }

    #[tokio::test]
    async fn no_session_starts_before_the_first_fetch_of_its_target_which_a_start_by_hand_awaits() {
        let mut scene = Scene::looking(crate::Intervals {
            ask_origin: Duration::from_millis(200),
            ..crate::Intervals::default()
        })
        .await;
        scene.tip_at_main().await;
        // The origin cannot be reached until it is moved to where the policy says it is.
        let reachable = scene.repository.root.path().join("reachable.git");
        let origin = scene
            .origin_mode(Some(&reachable.display().to_string()))
            .await;
        let founder = scene.fixture.founder_actor();
        scene.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = scene
            .write(0, founder, into_release("fix"))
            .await
            .id()
            .into();

        crate::caught_up(&Arc::downgrade(&scene.daemon), &scene.loaded).await;
        let refused = scene
            .daemon
            .start_session(
                scene.fixture.workforce(),
                &scene.loaded,
                wf_core::name::AgentName::new("coder").unwrap(),
                item,
                wf_core::session::SessionRole::Work,
            )
            .await;
        assert!(
            matches!(&refused, Err(SessionError::AwaitingTarget(target)) if *target == branch("release")),
            "{refused:?}"
        );
        assert_eq!(scene.state().await.sessions().count(), 0);
        assert_eq!(missing(&scene), [], "the principal has nothing to do");

        let release = branch("release");
        let mut fetched = std::pin::pin!(scene.daemon.await_first_fetch(&scene.loaded, &release));
        tokio::select! {
            biased;
            _ = &mut fetched => panic!("nothing is fetched yet"),
            () = tokio::task::yield_now() => {}
        }
        let first = scene.repository.work("first", "first.txt", "x\n");
        scene.move_at_origin(&origin, "first", "release");
        std::fs::rename(&origin, &reachable).unwrap();
        fetched.await.unwrap();
        scene
            .wait_for("release begins where the origin has it", |state| {
                state.target_commit(&release) == Some(first)
            })
            .await;
    }

    async fn hold(
        scene: &Scene,
        principal: PrincipalKey,
        item: TaskId,
        reviewed: CommitId,
        claiming: Claiming,
    ) -> bool {
        scene
            .daemon
            .hold_merge(
                scene.fixture.workforce(),
                &scene.loaded,
                principal,
                item,
                reviewed,
                claiming,
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_earliest_claim_of_a_device_that_is_there_holds_a_merge() {
        let mut scene = Scene::new().await;
        let founder = scene.fixture.founder_actor();
        let item: TaskId = scene.write(0, founder, create("work")).await.id().into();
        let reviewed = scene.repository.main();
        let principal = scene.fixture.founder.key();
        assert!(!hold(&scene, principal, item, reviewed, Claiming::Keep).await);
        let daemon = scene.daemon_actor();
        scene.write(1, daemon, merge_claimed(item, reviewed)).await;
        assert!(
            !hold(&scene, principal, item, reviewed, Claiming::Claim).await,
            "device 1 claimed it first, and is there"
        );

        let lease = scene.state().await.lease();
        scene
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        assert!(hold(&scene, principal, item, reviewed, Claiming::Claim).await);
        let state = scene.state().await;
        let claims: Vec<_> = match state.task(item) {
            Some(wf_core::item::TaskEntry::Live(live)) => {
                live.merge_claims().map(|claim| claim.device).collect()
            }
            _ => panic!("the item is live"),
        };
        assert_eq!(
            claims.len(),
            2,
            "device 0 claimed it once device 1 was gone"
        );
        assert!(hold(&scene, principal, item, reviewed, Claiming::Claim).await);
    }

    #[tokio::test]
    async fn a_device_claims_no_merge_before_it_has_the_commit() {
        let mut scene = Scene::new().await;
        let founder = scene.fixture.founder_actor();
        let item: TaskId = scene.write(0, founder, create("work")).await.id().into();
        let principal = scene.fixture.founder.key();
        let reviewed = scene.repository.work("reviewed", "reviewed.txt", "x\n");
        assert!(!hold(&scene, principal, item, reviewed, Claiming::Claim).await);
        let claims = |state: &State| match state.task(item) {
            Some(wf_core::item::TaskEntry::Live(live)) => live.merge_claims().count(),
            _ => panic!("the item is live"),
        };
        assert_eq!(claims(&scene.state().await), 0, "not claimed");

        scene.fetch("reviewed", "refs/test/reviewed");
        assert!(hold(&scene, principal, item, reviewed, Claiming::Claim).await);
        assert_eq!(claims(&scene.state().await), 1);
    }
}
