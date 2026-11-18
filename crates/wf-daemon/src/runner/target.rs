//! Keeping the target branch of `<wf>/git` where the log says it is (SPEC §10). A push of the
//! principal is written as `TargetMoved` onto the tip the log names; the branch follows the end of
//! the chain, forward or, after a move of this device lost a fork, back to the winner; and an item
//! whose merge lost goes back to `review` to be merged again. A branch that shares no history with
//! the tip is none of these: it waits for the principal, who adopts it or puts it back.
//!
//! In merge mode `origin` the origin moves the target instead of the principal: a move of its
//! target that goes on from the tip is written as `TargetMoved`, a rewrite waits for the
//! principal, and a push to `wf` is put back and waits until the origin has it.

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

use wf_core::claims::Presence;
use wf_core::event::{Commented, EventBody, TargetMoved};
use wf_core::id::{CommentId, ItemId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey, PrincipalKey};
use wf_core::item::ItemState;
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_vcs::{GitCli, VcsError};

use super::origin::followed_origin;
use super::{SessionError, blocking};
use crate::{Daemon, Loaded};

/// How often the files of the target branch are read for a push of the principal, which nothing
/// announces. Git runs only when they say the branch moved.
const LOOK_FOR_PUSHES: Duration = Duration::from_secs(5);

/// Where this daemon last saw the target branch of `<wf>/git`. Held while the branch moves and
/// while the event that says so is written, so that a merge of this daemon is never taken for a
/// push, nor a push for a merge.
#[derive(Default)]
pub(crate) struct TargetBranch {
    pub(super) seen: tokio::sync::Mutex<Option<CommitId>>,
    /// Notified when a fetch of the origin's target went through, which may have moved it.
    pub(super) origin_fetched: tokio::sync::Notify,
    /// For the tests: the heads of the log the follower last finished with.
    #[cfg(test)]
    followed: tokio::sync::watch::Sender<BTreeSet<wf_core::id::EventId>>,
}

/// Whether the target branch of `<wf>/git` is where the log says after a pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TargetAt {
    /// At `at`, the end of the chain, or where it was when the log names no tip yet: a merge may
    /// start on it, and only on it.
    Tip { at: CommitId },
    /// Elsewhere: the tip is still to arrive, or a push was just written and the log has not
    /// settled on it. A merge waits.
    Elsewhere,
    /// At `branch`, which shares no history with `tip`, the tip the log names. No pass changes
    /// that: a merge waits for the principal.
    Unrelated { branch: CommitId, tip: CommitId },
}

/// What a pass does with the target branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Follow {
    /// It is where the log says, at `at`.
    Stays { at: CommitId },
    /// It cannot follow yet: the tip has not arrived.
    Waits,
    /// It shares no history with the tip: rewritten, or not the repository it should be. It stays
    /// where it is until the principal says.
    Unrelated { branch: CommitId, tip: CommitId },
    /// The principal pushed, or in merge mode `origin` the origin moved: write the move.
    Record { commit: CommitId, onto: CommitId },
    /// Forward to the tip, or back to it from a move that lost a fork.
    Moves { from: CommitId, to: CommitId },
    /// In merge mode `origin`, back to the tip from a push of the principal, which only the
    /// origin can move it from.
    PutsBack { push: CommitId, tip: CommitId },
}

/// What moves the target besides the merges of the workforce, as `[merge] mode` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mover {
    /// `local`: the principal, who pushes to `wf`.
    Principal,
    /// `origin`: the origin, whose target this device fetches if `fetches`. A push to `wf` is
    /// not taken.
    Origin { fetches: bool },
}

/// What a pass finds of the origin's target.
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

/// What a pass reads from the log.
struct Reading {
    target: String,
    tip: Option<CommitId>,
    /// Every commit a move of the target left or made, on the chain or not.
    been_at: BTreeSet<CommitId>,
    principal: Option<PrincipalKey>,
    /// The items whose merge lost a fork that this device sends back, with the commit it made.
    lost_merges: Vec<(ItemId, CommitId)>,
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

fn read(state: &State, own: DeviceKey, presence: &Presence, now_ms: u64) -> Option<Reading> {
    let policy = &state.policy()?.policy;
    let lost_merges = state
        .lost_merges(own, presence, now_ms)
        .into_iter()
        .filter_map(|item| {
            let wf_core::item::ItemEntry::Live(live) = state.item(item)? else {
                return None;
            };
            let lost = live.all_merges().max_by_key(|merge| merge.merged_at())?;
            Some((item, lost.commit))
        })
        .collect();
    Some(Reading {
        target: policy.merge.target.clone(),
        tip: state.target(),
        been_at: state
            .target_moves()
            .flat_map(|step| [step.commit, step.onto])
            .collect(),
        principal: state.principal_of(&own),
        lost_merges,
        mover: mover(state, own)?,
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
    let branch = match git.branch_head(&reading.target) {
        Ok(branch) => branch,
        Err(VcsError::NoBranch(_)) => {
            return Ok(Pass {
                branch: None,
                follow: Follow::Waits,
                origin: OriginAt::Waits,
                push_landed: false,
            });
        }
        Err(error) => return Err(error),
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
        (Mover::Origin { fetches: true }, Some(here)) => origin_at(git, &reading.target, here)?,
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

/// What the log says of the target that a pass acts on. A change of the log that leaves it as it
/// was needs no pass, so that not every event runs git.
#[derive(PartialEq, Eq)]
struct Watched {
    target: Option<String>,
    tip: Option<CommitId>,
    moves: usize,
    lost_merges: Vec<ItemId>,
    mover: Option<Mover>,
}

/// What woke the follower.
enum Woke {
    LogChanged,
    CommitsArrived,
    LookForPushes,
    OriginFetched,
}

/// Follows the target of a workforce for as long as the daemon runs and its storage does: when
/// what the log says of it changes, when commits arrived, and when the branch moved, a push that
/// nothing announces.
pub(crate) async fn run_target(daemon: Weak<Daemon>, workforce: WorkforceId, loaded: Arc<Loaded>) {
    let Some(mut halted) = daemon.upgrade().map(|strong| strong.halted.subscribe()) else {
        return;
    };
    let mut heads = loaded.storage.watch_heads();
    let mut arrived = loaded.commits.arrived.subscribe();
    let mut watched = None;
    // The branch as its files said before the last pass that left it at the tip; `None` when the
    // last pass did not, so that the next look runs one.
    let mut followed_from = None;
    // Ticks however often the log changes; the first tick is at once.
    let mut look_for_pushes = tokio::time::interval(LOOK_FOR_PUSHES);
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
            () = loaded.target.origin_fetched.notified() => Woke::OriginFetched,
        };
        let Some(strong) = daemon.upgrade() else {
            return;
        };
        // What the state read below holds at least.
        #[cfg(test)]
        let reading = heads.borrow().clone();
        let (own, presence, now_ms) = (strong.device(), strong.presence_now(), wf_store::now_ms());
        let now = strong
            .read(&loaded, move |state| Watched {
                target: state
                    .policy()
                    .map(|policy| policy.policy.merge.target.clone()),
                tip: state.target(),
                moves: state.target_moves().count(),
                lost_merges: state.lost_merges(own, &presence, now_ms),
                mover: mover(state, own),
            })
            .await
            .ok();
        let branch = branch_from_files(&loaded, now.as_ref()).await;
        let due = match woke {
            Woke::LogChanged => false,
            // The tip may be what arrived, or the origin may have moved.
            Woke::CommitsArrived | Woke::OriginFetched => true,
            Woke::LookForPushes => branch.is_none() || branch != followed_from,
        };
        if due || now != watched {
            watched = now;
            followed_from = match strong.follow_target(workforce, &loaded).await {
                // Only a change of the branch or of the log changes what a pass finds.
                Ok(TargetAt::Tip { .. } | TargetAt::Unrelated { .. }) => branch,
                Ok(TargetAt::Elsewhere) => None,
                Err(error) => {
                    tracing::warn!(
                        "could not follow the target branch: {}",
                        wf_core::error_chain(&error)
                    );
                    None
                }
            };
        }
        #[cfg(test)]
        loaded.target.followed.send_replace(reading);
        drop(strong);
    }
}

/// Where the target branch is, as its files in `<wf>/git` say without git. `None` when they do not
/// tell, or the repository has not been opened yet.
async fn branch_from_files(loaded: &Loaded, watched: Option<&Watched>) -> Option<CommitId> {
    let git = loaded.bare.get()?.clone();
    let target = watched?.target.clone()?;
    tokio::task::spawn_blocking(move || git.branch_head_from_files(&target))
        .await
        .ok()
        .flatten()
}

impl Daemon {
    /// One pass: writes a push of the principal as a move of the target, moves the branch to the
    /// end of the chain, and sends the items whose merge lost a fork back to `review`.
    pub(super) async fn follow_target(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
    ) -> Result<TargetAt, SessionError> {
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Ok(TargetAt::Elsewhere);
        };
        let mut seen = loaded.target.seen.lock().await;
        // A push written in the first round is settled by the log in the second.
        let mut at = TargetAt::Elsewhere;
        for _ in 0..2 {
            let Some((pass, reading)) = self.look(workforce, loaded, &git, &mut seen).await? else {
                return Ok(TargetAt::Elsewhere);
            };
            self.send_back_lost_merges(loaded, &reading).await?;
            self.note_target_faults(workforce, &reading, &pass);
            match pass.follow {
                Follow::Stays { at } => return Ok(TargetAt::Tip { at }),
                Follow::Waits => return Ok(TargetAt::Elsewhere),
                Follow::Unrelated { branch, tip } => {
                    return Ok(TargetAt::Unrelated { branch, tip });
                }
                Follow::Moves { from, to } => {
                    let (git, target) = (git.clone(), reading.target.clone());
                    let moved = blocking(move || git.move_target(&target, from, to)).await??;
                    if moved {
                        *seen = Some(to);
                        return Ok(TargetAt::Tip { at: to });
                    }
                    // Something moved it meanwhile, a push say: the next pass sees it.
                    return Ok(TargetAt::Elsewhere);
                }
                Follow::PutsBack { push, tip } => {
                    let (git, target) = (git.clone(), reading.target.clone());
                    let moved = blocking(move || git.move_target(&target, push, tip)).await??;
                    if !moved {
                        return Ok(TargetAt::Elsewhere);
                    }
                    self.faults
                        .note_push_not_on_origin(workforce, &reading.target, push, tip);
                    *seen = Some(tip);
                    return Ok(TargetAt::Tip { at: tip });
                }
                Follow::Record { commit, onto } => {
                    let Some(principal) = reading.principal else {
                        return Err(SessionError::NotBound);
                    };
                    self.author(
                        loaded,
                        Actor::Daemon(principal),
                        EventBody::TargetMoved(TargetMoved { commit, onto }),
                    )
                    .await?;
                    at = TargetAt::Elsewhere;
                }
            }
        }
        Ok(at)
    }

    /// Remembers what a pass found wrong with the target and the origin, and forgets what it
    /// found right again.
    fn note_target_faults(&self, workforce: WorkforceId, reading: &Reading, pass: &Pass) {
        match pass.follow {
            Follow::Stays { .. }
            | Follow::Waits
            | Follow::Record { .. }
            | Follow::Moves { .. }
            | Follow::PutsBack { .. } => {
                self.faults.target_followed(workforce, &reading.target);
            }
            Follow::Unrelated { branch, tip } => {
                self.faults
                    .note_unrelated_target(workforce, &reading.target, branch, tip);
            }
        }
        match pass.origin {
            OriginAt::NotFollowed | OriginAt::Follows | OriginAt::MovedOn { .. } => {
                self.faults.origin_followed(workforce);
            }
            OriginAt::Waits => {}
            OriginAt::Rewritten { origin, tip } => {
                self.faults
                    .note_rewritten_origin(workforce, &reading.target, origin, tip);
            }
        }
        if pass.push_landed {
            self.faults.push_landed(workforce);
        }
    }

    /// Reads the log and the branch, and works out what a pass does. `None` without a policy.
    async fn look(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        git: &GitCli,
        seen: &mut Option<CommitId>,
    ) -> Result<Option<(Pass, Reading)>, SessionError> {
        let own = self.device();
        let (presence, now_ms) = (self.presence_now(), wf_store::now_ms());
        let reading = self
            .read(loaded, move |state| read(state, own, &presence, now_ms))
            .await?;
        let Some(reading) = reading else {
            return Ok(None);
        };
        let (pass_git, last) = (git.clone(), *seen);
        let waiting_push = self
            .faults
            .push_not_on_origin(workforce)
            .map(|push| push.commit);
        let (pass, reading) = blocking(move || {
            Ok::<_, VcsError>((decide(&pass_git, &reading, last, waiting_push)?, reading))
        })
        .await??;
        *seen = pass.branch.or(*seen);
        Ok(Some((pass, reading)))
    }

    /// The principal says that `commit`, a rewrite of the target, is right: writes it as a move
    /// from the tip. Either the target branch shares no history with the tip and is still at
    /// `commit`, the one they looked at; or it is at the tip, and `commit` is in `<wf>/git` beside
    /// it, rewritten below the tip, where no pass takes it for a push.
    pub(crate) async fn adopt_target(
        &self,
        workforce: WorkforceId,
        loaded: &Loaded,
        commit: CommitId,
    ) -> Result<(), SessionError> {
        let Some(git) = self.open_bare_repository(workforce, loaded).await? else {
            return Err(SessionError::TargetMoving);
        };
        let mut seen = loaded.target.seen.lock().await;
        let Some((pass, reading)) = self.look(workforce, loaded, &git, &mut seen).await? else {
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
            Follow::Waits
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
            EventBody::TargetMoved(TargetMoved { commit, onto }),
        )
        .await?;
        drop(seen);
        self.follow_target(workforce, loaded).await?;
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
                merged.short(),
                reading.target,
                reading.target
            );
            let comment = self
                .author(
                    loaded,
                    Actor::Daemon(principal),
                    EventBody::Commented(Commented::plain(*item, text)),
                )
                .await?;
            let because = Some(CommentId::from(comment.id()));
            self.move_item(loaded, principal, *item, ItemState::Review, because, None)
                .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use tempfile::TempDir;
    use wf_core::event::Event;
    use wf_core::target::MoveCause;
    use wf_core::testing::*;
    use wf_net::Network;
    use wf_store::{RedbStore, Replica};
    use wf_vcs::testing::{TestRepository, git_in};

    use super::super::merge::{Attempt, Claiming, MergeRequest};
    use super::*;
    use crate::{DataDir, Launch};

    /// A daemon on device 0 of a workforce with two devices, whose `<wf>/git` has the `main` of
    /// `repository`.
    struct Scene {
        _directory: TempDir,
        fixture: Fixture,
        daemon: Arc<Daemon>,
        loaded: Arc<Loaded>,
        repository: TestRepository,
        clock: u64,
    }

    impl Scene {
        async fn new() -> Self {
            let directory = TempDir::new().unwrap();
            let fixture = Fixture::new(2);
            let workforce = fixture.workforce();
            let store_directory = directory.path().join(workforce.to_string());
            std::fs::create_dir_all(&store_directory).unwrap();
            let mut replica = Replica::open(
                RedbStore::open(store_directory.join(crate::data_dir::STORE_FILE)).unwrap(),
                workforce,
            )
            .unwrap();
            replica.receive(fixture.genesis.clone()).unwrap();
            drop(replica);
            // Merged unsigned, whatever the git config of the one running the tests says.
            let machine_config = directory.path().join("config.toml");
            std::fs::write(&machine_config, "[commits]\nmerge_signing = \"unsigned\"\n").unwrap();
            let daemon = Daemon::start(
                Launch {
                    data_dir: DataDir::new(directory.path().to_path_buf()),
                    socket: directory.path().join("daemon.sock"),
                    network: Network::Direct,
                    harnesses: Default::default(),
                    machine_config: Some(machine_config),
                    wf_binary: None,
                },
                fixture.devices[0].clone(),
            )
            .await
            .unwrap();
            let loaded = daemon.workforce(workforce).await.unwrap();
            let scene = Self {
                _directory: directory,
                fixture,
                daemon,
                loaded,
                repository: TestRepository::new(),
                clock: 2_000,
            };
            scene.fetch("main", "refs/heads/main");
            scene
        }

        fn bare(&self) -> PathBuf {
            self.daemon.bare_repository(self.fixture.workforce())
        }

        /// Fetches `branch` of the repository into `reference` of `<wf>/git`.
        fn fetch(&self, branch: &str, reference: &str) {
            let source = self.repository.directory().display().to_string();
            let refspec = format!("+refs/heads/{branch}:{reference}");
            git_in(&self.bare(), &["fetch", "--quiet", &source, &refspec]);
        }

        /// A commit on `branch` of the repository, present in `<wf>/git` without moving `main`.
        fn commit(&self, branch: &str) -> CommitId {
            let commit = self
                .repository
                .work(branch, &format!("{branch}.txt"), "x\n");
            self.fetch(branch, &format!("refs/test/{branch}"));
            commit
        }

        /// The principal pushes `branch` of the repository to `main`.
        fn push(&self, branch: &str) {
            self.fetch(branch, "refs/heads/main");
        }

        /// A commit with the tree of `main` and no history, as a rewrite of the root leaves: in
        /// `<wf>/git`, without moving `main`.
        fn rewritten(&self) -> CommitId {
            let bare = self.bare();
            let commit = git_in(
                &bare,
                &[
                    "-c",
                    "user.name=principal",
                    "-c",
                    "user.email=principal@example.com",
                    "commit-tree",
                    "main^{tree}",
                    "-m",
                    "rewritten",
                ],
            );
            git_in(&bare, &["update-ref", "refs/test/rewritten", &commit]);
            CommitId::Git(commit.parse().unwrap())
        }

        /// `main` of `<wf>/git` rewritten by a direct write of the ref, as no push can.
        fn rewrite(&self) -> CommitId {
            let rewritten = self.rewritten();
            let bare = self.bare();
            git_in(
                &bare,
                &["update-ref", "refs/heads/main", &rewritten.to_string()],
            );
            rewritten
        }

        /// A commit on `parent` with its tree, made in `<wf>/git` without moving `main`.
        fn commit_on(&self, parent: CommitId, name: &str) -> CommitId {
            let bare = self.bare();
            let commit = git_in(
                &bare,
                &[
                    "-c",
                    "user.name=principal",
                    "-c",
                    "user.email=principal@example.com",
                    "commit-tree",
                    &format!("{parent}^{{tree}}"),
                    "-p",
                    &parent.to_string(),
                    "-m",
                    name,
                ],
            );
            git_in(
                &bare,
                &["update-ref", &format!("refs/test/{name}"), &commit],
            );
            CommitId::Git(commit.parse().unwrap())
        }

        /// `main` rewritten below its tip, as a `git filter-branch` of its last commit leaves it:
        /// the same tree on the same parent, with a new message. In `<wf>/git` beside `main`, as
        /// the principal's push of it to another branch of `wf` puts it.
        fn rewritten_below(&self) -> CommitId {
            let bare = self.bare();
            let commit = git_in(
                &bare,
                &[
                    "-c",
                    "user.name=principal",
                    "-c",
                    "user.email=principal@example.com",
                    "commit-tree",
                    "main^{tree}",
                    "-p",
                    "main^",
                    "-m",
                    "rewritten below the tip",
                ],
            );
            git_in(&bare, &["update-ref", "refs/heads/rewrite", &commit]);
            CommitId::Git(commit.parse().unwrap())
        }

        /// The log at a push on top of `main` of the repository, which a rewrite below the tip
        /// replaces; returns the push.
        async fn pushed_on_main(&mut self) -> CommitId {
            self.tip_at_main().await;
            let pushed = self.commit("pushed");
            self.push("pushed");
            assert_eq!(self.follow().await, Some(pushed));
            pushed
        }

        /// An item in `review` with work submitted at `reviewed`.
        async fn submitted(&mut self, reviewed: CommitId) -> (ItemId, wf_core::id::SessionId) {
            let founder = self.fixture.founder_actor();
            self.write(0, founder.clone(), define_agent("coder")).await;
            let item: ItemId = self
                .write(0, founder.clone(), create("task", "work"))
                .await
                .id()
                .into();
            let session = self
                .write(0, founder.clone(), start_session("coder", item))
                .await
                .id()
                .into();
            self.write(0, founder.clone(), moved(item, ItemState::Review))
                .await;
            self.write(0, founder, submit_session(session, reviewed))
                .await;
            (item, session)
        }

        async fn adopt(&self, commit: CommitId) -> Result<(), SessionError> {
            self.daemon
                .adopt_target(self.fixture.workforce(), &self.loaded, commit)
                .await
        }

        fn unrelated(&self) -> Option<crate::UnrelatedTarget> {
            self.daemon
                .faults
                .current_in(self.fixture.workforce())
                .unrelated_target
        }

        /// Waits for what the dispatcher does to the item to show in the state.
        async fn wait_for(&self, what: &str, done: impl Fn(&State) -> bool) -> State {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let state = self.state().await;
                if done(&state) {
                    return state;
                }
                assert!(tokio::time::Instant::now() < deadline, "{what}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        fn main(&self) -> CommitId {
            GitCli::open(&self.bare())
                .unwrap()
                .branch_head("main")
                .unwrap()
        }

        fn daemon_actor(&self) -> Actor {
            Actor::Daemon(self.fixture.founder.key())
        }

        /// Writes `body` as `actor` on device `device`.
        async fn write(&mut self, device: usize, actor: Actor, body: EventBody) -> Event {
            self.clock += 1;
            let (signer, now) = (self.fixture.devices[device].clone(), self.clock);
            self.loaded
                .storage
                .with(move |replica| replica.author(&signer, actor, now, body))
                .await
                .unwrap()
                .unwrap()
        }

        async fn state(&self) -> State {
            State::clone(&self.daemon.snapshot(&self.loaded).await.unwrap())
        }

        /// What device 1 writes on `state`, as it saw the log then: it wins a fork with anything
        /// written here after it.
        fn written_apart(&self, state: &State, body: EventBody) -> Event {
            self.fixture
                .author_as(state, 1, self.daemon_actor(), self.clock, body)
        }

        async fn receive(&self, event: Event) {
            self.loaded
                .storage
                .with(move |replica| replica.receive(event).map(|_| ()))
                .await
                .unwrap()
                .unwrap();
        }

        /// Where a pass leaves the branch, if at the tip.
        async fn follow(&self) -> Option<CommitId> {
            match self
                .daemon
                .follow_target(self.fixture.workforce(), &self.loaded)
                .await
                .unwrap()
            {
                TargetAt::Tip { at } => Some(at),
                TargetAt::Elsewhere | TargetAt::Unrelated { .. } => None,
            }
        }

        /// Sets merge mode `origin`, with a bare copy of the repository as the origin, and returns
        /// it. `repository` names the origin instead when given.
        async fn origin_mode(&mut self, repository: Option<&str>) -> PathBuf {
            let origin = wf_vcs::testing::origin_of(&self.repository);
            let named = repository.map_or_else(|| origin.display().to_string(), str::to_string);
            let source = wf_core::policy::DEFAULT_POLICY_TOML.replace(
                "mode = \"local\"",
                &format!("mode = \"origin\"\nrepository = \"{named}\""),
            );
            let state = self.state().await;
            let fixture = &self.fixture;
            let body = fixture.policy_set(&state, 0, self.clock + 1, &fixture.founder, &source);
            let founder = self.fixture.founder_actor();
            self.write(0, founder, body).await;
            if repository.is_none() {
                // The daemon fetches it at once; a fetch of the test's own after it then takes no
                // lock that one holds.
                let git = GitCli::open(&self.bare()).unwrap();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                while git.origin_branch("main").unwrap().is_none() {
                    assert!(tokio::time::Instant::now() < deadline, "the daemon fetches");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            origin
        }

        /// Someone moves `main` of the origin to `branch` of the repository, forced.
        fn move_origin(&self, origin: &Path, branch: &str) {
            let refspec = format!("+refs/heads/{branch}:refs/heads/main");
            git_in(
                &self.repository.directory(),
                &["push", "--quiet", &origin.display().to_string(), &refspec],
            );
        }

        async fn fetch_origin(&self) {
            let state = self.state().await;
            let followed = super::super::origin::followed_origin(&state, self.daemon.device())
                .expect("this device follows the origin");
            self.daemon
                .fetch_origin(self.fixture.workforce(), &self.loaded, followed)
                .await
                .unwrap();
        }

        fn faults(&self) -> crate::MachineFaults {
            self.daemon.faults.current_in(self.fixture.workforce())
        }

        /// The log names `main` of the repository as the tip, moved there by device 1.
        async fn tip_at_main(&mut self) -> CommitId {
            let main = self.repository.main();
            let before = self.repository.work("before", "before.txt", "x\n");
            let actor = self.daemon_actor();
            self.write(1, actor, target_moved(main, before)).await;
            main
        }
    }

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
        let tip = state.target_tip().unwrap();
        assert_eq!(
            (tip.commit, tip.onto, tip.cause),
            (ahead, main, MoveCause::Push)
        );
        scene.follow().await;
        assert_eq!(
            scene.state().await.target_moves().count(),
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
        assert_eq!(scene.state().await.target_moves().count(), 2);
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
        assert_eq!(scene.state().await.target(), Some(ahead));
        let found = scene
            .faults()
            .rewritten_origin
            .expect("the principal is told");
        assert_eq!((found.origin, found.tip), (rewritten, ahead));

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        let tip = state.target_tip().unwrap();
        assert_eq!((tip.commit, tip.onto), (rewritten, ahead));
        assert_eq!(scene.main(), rewritten);
        assert_eq!(scene.faults().rewritten_origin, None);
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
        let waiting = scene.faults().push_not_on_origin.expect("it waits");
        assert_eq!((waiting.commit, waiting.tip), (pushed, main));
        let state = scene.state().await;
        assert_eq!(state.target(), Some(main), "not written");
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());

        // The principal pushes it to the origin.
        scene.move_origin(&origin, "pushed");
        scene.fetch_origin().await;
        assert_eq!(scene.follow().await, Some(pushed));
        assert_eq!(scene.faults().push_not_on_origin, None);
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
        assert_eq!(state.target(), Some(pushed));
        let tip = state.target_tip().unwrap();
        assert_eq!(
            (tip.onto, tip.cause, tip.device),
            (main, MoveCause::Push, scene.fixture.devices[0].key())
        );
        // Written once.
        scene.follow().await;
        assert_eq!(scene.state().await.target_moves().count(), 2);
    }

    /// Nothing wakes the follower for a push: it reads the branch now and then, and writes it.
    #[tokio::test]
    async fn the_follower_sees_a_push_by_itself() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let mut heads = scene.loaded.storage.watch_heads();
        let now = heads.borrow().clone();
        let mut followed = scene.loaded.target.followed.subscribe();
        followed
            .wait_for(|followed| *followed == now)
            .await
            .unwrap();
        let pushed = scene.commit("pushed");
        scene.push("pushed");

        let written = async {
            while scene.state().await.target() != Some(pushed) {
                heads.changed().await.unwrap();
            }
        };
        tokio::time::timeout(LOOK_FOR_PUSHES * 4, written)
            .await
            .expect("the push is written");
        assert_eq!(scene.state().await.target_tip().unwrap().onto, main);
    }

    #[tokio::test]
    async fn a_target_rewritten_past_the_tip_stays_there_and_is_reported_once() {
        let mut scene = Scene::new().await;
        let main = scene.tip_at_main().await;
        assert_eq!(scene.follow().await, Some(main));
        let rewritten = scene.rewrite();

        let pass = scene
            .daemon
            .follow_target(scene.fixture.workforce(), &scene.loaded)
            .await
            .unwrap();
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
        assert_eq!(scene.state().await.target(), Some(main), "nothing written");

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
        assert_eq!(state.target(), Some(rewritten));
        let tip = state.target_tip().unwrap();
        assert_eq!((tip.onto, tip.cause), (main, MoveCause::Push));
        assert_eq!(scene.unrelated(), None);
        assert_eq!(scene.follow().await, Some(rewritten));
        assert_eq!(
            scene.state().await.target_moves().count(),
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
        assert_eq!(scene.state().await.target(), Some(pushed));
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
        assert_eq!(scene.state().await.target(), Some(main));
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
        assert_eq!(state.target(), Some(rewritten));
        let tip = state.target_tip().unwrap();
        assert_eq!((tip.onto, tip.cause), (pushed, MoveCause::Push));
        assert!(state.lost_pushes(scene.fixture.founder.key()).is_empty());
        assert_eq!(scene.main(), rewritten);
        assert_eq!(scene.follow().await, Some(rewritten));

        let reviewed = scene.commit_on(rewritten, "reviewed");
        let (item, _) = scene.submitted(reviewed).await;
        let state = scene
            .wait_for("the dispatcher merges it", |state| {
                state.live_state(item) == Some(ItemState::Done)
            })
            .await;
        let tip = state.target_tip().unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (rewritten, MoveCause::Merge { item }),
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

        scene.adopt(rewritten).await.unwrap();
        let state = scene.state().await;
        assert_eq!(state.target(), Some(rewritten));
        assert_eq!(state.target_tip().unwrap().onto, pushed);
        assert!(lost(&state).is_empty());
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
                state.live_state(item) == Some(ItemState::Open)
            })
            .await;
        let Some(wf_core::item::ItemEntry::Live(live)) = state.item(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merges().count(), 0);
        assert_eq!(live.comments().len(), 1, "it says why");
        assert_eq!(state.target(), Some(rewritten), "the old history stays out");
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
        assert_eq!(scene.state().await.target_moves().count(), 2);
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
            .merge_item(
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
        let Some(wf_core::item::ItemEntry::Live(live)) = state.item(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merge_claims().count(), 0, "a merge that cannot start");
        assert_eq!(live.state(), ItemState::Review);
        assert_eq!(
            live.comments().len(),
            1,
            "the session that did the work hears"
        );
        assert_eq!(state.target(), Some(main));

        scene.adopt(rewritten).await.unwrap();
        let state = scene
            .wait_for("the dispatcher merges it", |state| {
                state.live_state(item) == Some(ItemState::Done)
            })
            .await;
        let tip = state.target_tip().unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (rewritten, MoveCause::Merge { item }),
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
                state.live_state(item) == Some(ItemState::Open)
            })
            .await;
        let Some(wf_core::item::ItemEntry::Live(live)) = state.item(item) else {
            panic!("the item is live");
        };
        assert_eq!(live.merges().count(), 0);
        assert_eq!(live.comments().len(), 1, "it says why");
        let comment = *live.comments().keys().next().unwrap();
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
        assert_eq!(state.target(), Some(rewritten));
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
        assert_eq!(state.target(), Some(winner));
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
            let mut followed = loaded.target.followed.subscribe();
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
        let item: ItemId = scene
            .write(0, founder.clone(), create("task", "work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        scene
            .write(0, founder.clone(), moved(item, ItemState::Review))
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
            if state.live_state(item) == Some(ItemState::Done) {
                break state;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the dispatcher merges it"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let steps: Vec<_> = state
            .target_moves()
            .map(|step| (step.onto, step.cause))
            .collect();
        assert!(
            steps.contains(&(main, MoveCause::Push)),
            "the push is written"
        );
        let tip = state.target_tip().unwrap();
        assert_eq!(
            (tip.onto, tip.cause),
            (pushed, MoveCause::Merge { item }),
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
        let item: ItemId = scene
            .write(0, founder.clone(), create("task", "work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        scene
            .write(0, founder.clone(), moved(item, ItemState::Review))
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
        let mut seen = loaded.target.seen.lock().await;
        scene.push("merge");
        let daemon = scene.daemon_actor();
        scene
            .write(0, daemon, merged_onto(item, reviewed, merge, main))
            .await;
        *seen = Some(merge);
        drop(seen);
        scene.write(0, founder, moved(item, ItemState::Done)).await;
        assert_eq!(scene.follow().await, Some(merge));
        assert_eq!(scene.state().await.live_state(item), Some(ItemState::Done));

        scene.receive(apart).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(scene.main(), winner);
        let state = scene.state().await;
        assert_eq!(state.live_state(item), Some(ItemState::Review));
        let own = scene.fixture.devices[0].key();
        assert!(
            state
                .lost_merges(own, &scene.daemon.presence_now(), wf_store::now_ms())
                .is_empty()
        );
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
        let item: ItemId = scene
            .write(0, founder.clone(), create("task", "work"))
            .await
            .id()
            .into();
        let session = scene
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        scene
            .write(0, founder.clone(), moved(item, ItemState::Review))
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
        scene.write(1, founder, moved(item, ItemState::Done)).await;
        scene.receive(apart).await;
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(
            scene.state().await.live_state(item),
            Some(ItemState::Done),
            "device 1 may still send it back itself"
        );

        let lease = scene.state().await.lease();
        scene
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        assert_eq!(scene.follow().await, Some(winner));
        assert_eq!(
            scene.state().await.live_state(item),
            Some(ItemState::Review)
        );
    }

    async fn hold(
        scene: &Scene,
        principal: PrincipalKey,
        item: ItemId,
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
        let item: ItemId = scene
            .write(0, founder, create("task", "work"))
            .await
            .id()
            .into();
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
        let claims: Vec<_> = match state.item(item) {
            Some(wf_core::item::ItemEntry::Live(live)) => {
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
        let item: ItemId = scene
            .write(0, founder, create("task", "work"))
            .await
            .id()
            .into();
        let principal = scene.fixture.founder.key();
        let reviewed = scene.repository.work("reviewed", "reviewed.txt", "x\n");
        assert!(!hold(&scene, principal, item, reviewed, Claiming::Claim).await);
        let claims = |state: &State| match state.item(item) {
            Some(wf_core::item::ItemEntry::Live(live)) => live.merge_claims().count(),
            _ => panic!("the item is live"),
        };
        assert_eq!(claims(&scene.state().await), 0, "not claimed");

        scene.fetch("reviewed", "refs/test/reviewed");
        assert!(hold(&scene, principal, item, reviewed, Claiming::Claim).await);
        assert_eq!(claims(&scene.state().await), 1);
    }
}
