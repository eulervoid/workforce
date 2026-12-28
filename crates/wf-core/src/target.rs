//! Each target branch as a chain in the log. A workforce has one target per task
//! ([`State::target_of`]), so the moves of each branch make a chain of their own, and what follows
//! is about the moves of one. Every move names its branch and the tip it moved from: a
//! `Merged` with `onto`, or a `TargetMoved` a daemon wrote for a push of the principal. Two moves
//! onto the same tip of the chain are a fork, and the earliest by `(hlc, EventId)` wins on every
//! device; the target is the end of the chain of winners. The chain starts at the earliest move,
//! whose `onto` no earlier move made: the tip the target had before the log named one. At each
//! tip it goes on with the earliest later move onto it, so a move made from a commit before the
//! chain came back to it is no fork, and moves that go round in a circle are followed round it.
//! A move off the chain that makes the same move as one on it, from the same tip to the same
//! commit, did not lose: the daemons of two devices that saw the origin move at once both write it.
//! A branch the principal makes after the founding begins with a move from its commit to itself.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::claims::Presence;
use crate::crdt::Stamp;
use crate::event::{BundleChange, Change, EventBody};
use crate::id::{BundleId, EventId, TaskId};
use crate::identity::{DeviceKey, PrincipalKey};
use crate::item::{Task, TaskState};
use crate::policy::BranchName;
use crate::session::CommitId;
use crate::state::{State, Workforce};

/// One move of a target branch, from `onto` to `commit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetMove {
    /// The branch that moved.
    pub target: BranchName,
    pub commit: CommitId,
    pub onto: CommitId,
    pub cause: MoveCause,
    /// The device whose `<wf>/git` moved, which wrote the event.
    pub device: DeviceKey,
    pub(crate) stamp: Stamp,
}

impl TargetMove {
    pub fn event(&self) -> EventId {
        self.stamp.id
    }
}

/// Whether work goes into a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetUse {
    /// It is the policy's target, or that of a task that is not finished.
    InUse,
    /// Work went into it, and no task that is not finished has it as its target.
    Left,
}

/// What moved the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MoveCause {
    /// The merge of the item's reviewed work.
    Merge { task: TaskId },
    /// A push of the principal to `wf`.
    Push,
}

/// The moves of one target branch, and the chain they make.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TargetChain {
    /// Every move of the branch that names the tip it moved from, on the chain or not.
    moves: BTreeMap<EventId, TargetMove>,
    /// The void moves of removed devices: never on the chain, but a repository may still be where
    /// they left it.
    void: BTreeMap<EventId, TargetMove>,
    /// The moves on the chain, oldest first, made again from `moves` whenever one is added.
    chain: Vec<EventId>,
    /// The `onto` of every move, so that it shows at once whether a new one only extends the
    /// chain.
    moved_from: BTreeSet<CommitId>,
}

/// What a move does to the chain of its branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Added {
    /// It is the new end, and no other move was lost or won by it.
    AtTheEnd,
    /// The chain was made again: any move of the branch may have been lost or won.
    MadeAgain,
}

impl TargetChain {
    /// Adds a move of the branch. The chain is a function of the set of moves, so the order they
    /// come in does not matter.
    ///
    /// Most moves are onto the tip, from a tip no other move left, to a commit no move left:
    /// such a move only extends the chain, and loses no other. Only the rest make the chain
    /// again from every move, which would make a fold of many moves quadratic.
    pub(crate) fn add(&mut self, step: TargetMove) -> Added {
        let extends = self
            .tip()
            .is_some_and(|tip| tip.commit == step.onto && tip.stamp < step.stamp)
            && step.commit != step.onto
            && !self.moved_from.contains(&step.onto)
            && !self.moved_from.contains(&step.commit)
            && !self.moves.contains_key(&step.stamp.id);
        let event = step.stamp.id;
        self.moved_from.insert(step.onto);
        self.moves.insert(event, step);
        if extends {
            self.chain.push(event);
            Added::AtTheEnd
        } else {
            self.chain = self.made_again();
            Added::MadeAgain
        }
    }

    pub(crate) fn add_void(&mut self, step: TargetMove) {
        self.void.insert(step.stamp.id, step);
    }

    /// Where the branch is: at the end of the chain, or while only void moves are known, where
    /// the first of them found it. `None` when that one only says where the branch began.
    fn commit(&self) -> Option<CommitId> {
        match self.tip() {
            Some(tip) => Some(tip.commit),
            None => {
                let first = self.void.values().min_by_key(|step| step.stamp)?;
                (first.commit != first.onto).then_some(first.onto)
            }
        }
    }

    /// The ids of the moves on the chain, in order, from all moves.
    fn made_again(&self) -> Vec<EventId> {
        let mut by_stamp: Vec<&TargetMove> = self.moves.values().collect();
        by_stamp.sort_by_key(|step| step.stamp);
        let Some((start, later)) = by_stamp.split_first() else {
            return Vec::new();
        };
        let mut chain = vec![start.stamp.id];
        let mut tip = start.commit;
        for step in later {
            if step.onto == tip {
                chain.push(step.stamp.id);
                tip = step.commit;
            }
        }
        chain
    }

    pub(crate) fn moves(&self) -> impl Iterator<Item = &TargetMove> {
        self.moves.values()
    }

    /// The moves on the chain, oldest first.
    pub(crate) fn chain(&self) -> impl Iterator<Item = &TargetMove> {
        self.chain.iter().filter_map(|event| self.moves.get(event))
    }

    fn tip(&self) -> Option<&TargetMove> {
        self.moves.get(self.chain.last()?)
    }

    /// The moves that lost a fork: those off the chain, but for one that makes the same move as a
    /// move on it, and one from a commit to itself, which only says where the branch began.
    pub(crate) fn lost(&self) -> BTreeSet<EventId> {
        let on_chain: BTreeSet<EventId> = self.chain.iter().copied().collect();
        let made: BTreeSet<(CommitId, CommitId)> =
            self.chain().map(|step| (step.onto, step.commit)).collect();
        self.moves()
            .filter(|step| {
                step.commit != step.onto
                    && !on_chain.contains(&step.stamp.id)
                    && !made.contains(&(step.onto, step.commit))
            })
            .map(|step| step.stamp.id)
            .collect()
    }
}

impl Workforce {
    /// The target of a task that names `own` and is in `bundle`: its own, else its bundle's, else
    /// the policy's.
    pub(crate) fn target_of<'a>(
        &'a self,
        own: Option<&'a BranchName>,
        bundle: Option<BundleId>,
    ) -> &'a BranchName {
        own.or_else(|| self.bundles.get(&bundle?)?.target())
            .unwrap_or(&self.policy.value().policy.merge.target)
    }

    pub(crate) fn target_of_task<'a>(&'a self, task: &'a Task) -> &'a BranchName {
        self.target_of(task.own_target(), task.bundle())
    }
}

impl State {
    /// The branch the work of `task` goes into: its own target, else its bundle's, else the
    /// policy's. `None` without a workforce.
    pub fn target_of<'a>(&'a self, task: &'a Task) -> Option<&'a BranchName> {
        Some(self.workforce.as_ref()?.target_of_task(task))
    }

    /// The branch the work of the task `id` goes into, also when it is archived. `None` when there
    /// is no such task.
    pub fn target_of_id(&self, id: TaskId) -> Option<&BranchName> {
        self.target_of(self.task_including_archived(id)?)
    }

    /// Whether a task that is not finished has `target` as its target.
    pub fn is_needed(&self, target: &BranchName) -> bool {
        self.live_tasks()
            .any(|task| !task.state().is_terminal() && self.target_of(task) == Some(target))
    }

    /// The branches work still goes into: the policy's target and those of the tasks that are not
    /// finished.
    pub fn targets_in_use(&self) -> BTreeSet<&BranchName> {
        self.policy()
            .map(|document| &document.policy.merge.target)
            .into_iter()
            .chain(
                self.live_tasks()
                    .filter(|task| !task.state().is_terminal())
                    .filter_map(|task| self.target_of(task)),
            )
            .collect()
    }

    /// The targets in use, and those left that the log names a move of: the merge that finishes
    /// the last task of a target leaves it, and has to reach every device all the same.
    pub fn targets(&self) -> BTreeMap<&BranchName, TargetUse> {
        let in_log = self
            .workforce
            .iter()
            .flat_map(|workforce| workforce.target_chains.keys())
            .map(|target| (target, TargetUse::Left));
        let in_use = self
            .targets_in_use()
            .into_iter()
            .map(|target| (target, TargetUse::InUse));
        // The later of two entries of one target counts.
        in_log.chain(in_use).collect()
    }

    /// The branch that `body` gives work to, for whoever writes it to make sure that it is there:
    /// the target of a new or edited task or bundle that the edit changes, and that of a task it
    /// opens. `None` when it gives work to none, or leaves it going into the policy's target.
    pub fn target_given_by(&self, body: &EventBody) -> Option<BranchName> {
        let workforce = self.workforce.as_ref()?;
        let policy_target = &workforce.policy.value().policy.merge.target;
        let target = match body {
            EventBody::TaskCreated(created) => {
                workforce.target_of(created.target.as_ref(), created.bundle)
            }
            EventBody::TaskEdited(edited) => {
                let task = self.task_including_archived(edited.task)?;
                let (mut own, mut bundle) = (task.own_target(), task.bundle());
                for change in &edited.changes {
                    if let Change::Target(target) = change {
                        own = target.as_ref();
                    } else if let Change::Bundle(changed) = change {
                        bundle = *changed;
                    }
                }
                let target = workforce.target_of(own, bundle);
                if target == workforce.target_of_task(task) {
                    return None;
                }
                target
            }
            EventBody::TaskMoved(moved) if moved.to == TaskState::Open => {
                self.target_of_id(moved.task)?
            }
            EventBody::BundleCreated(created) => created.target.as_ref()?,
            EventBody::BundleEdited(edited) => {
                let changed = edited
                    .changes
                    .iter()
                    .rev()
                    .find_map(|change| match change {
                        BundleChange::Target(target) => Some(target.as_ref()),
                        BundleChange::Title(_)
                        | BundleChange::Body(_)
                        | BundleChange::Priority(_) => None,
                    })??;
                if self.bundle(edited.bundle)?.target() == Some(changed) {
                    return None;
                }
                changed
            }
            EventBody::TaskMoved(_)
            | EventBody::BundleMoved(_)
            | EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::TaskLinked(_)
            | EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::Commented(_)
            | EventBody::SessionStarted(_)
            | EventBody::SessionEnded(_)
            | EventBody::Reviewed(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::SessionUsage(_)
            | EventBody::MentionsRead(_)
            | EventBody::MemberJoined(_)
            | EventBody::SessionTime(_)
            | EventBody::CheckRun(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::DraftRead(_)
            | EventBody::Unknown { .. } => return None,
        };
        (target != policy_target).then(|| target.clone())
    }

    /// Where the branch `target` is, as the log says: the end of its chain, or where it was before
    /// the void moves of a removed device when there are no others. `None` until a move of it names
    /// the tip it moved from.
    pub fn target_commit(&self, target: &BranchName) -> Option<CommitId> {
        self.target_chain(target)?.commit()
    }

    /// The move at the end of the chain of `target`, whose `commit` is where the branch is.
    pub fn target_tip(&self, target: &BranchName) -> Option<&TargetMove> {
        self.target_chain(target)?.tip()
    }

    fn target_chain(&self, target: &BranchName) -> Option<&TargetChain> {
        self.workforce.as_ref()?.target_chains.get(target)
    }

    fn target_chains(&self) -> impl Iterator<Item = &TargetChain> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.target_chains.values())
    }

    /// Every move of `target` the log names, on its chain or not, the void ones of removed devices
    /// too.
    pub fn target_moves(&self, target: &BranchName) -> impl Iterator<Item = &TargetMove> {
        self.target_chain(target)
            .into_iter()
            .flat_map(|chain| chain.moves().chain(chain.void.values()))
    }

    /// Every commit `target` was at on its chain, from where it started to its end. Without a
    /// rewrite each is in the history of the target; work that has one the target lacks was begun
    /// on a history the target was rewritten from.
    pub fn chain_commits(&self, target: &BranchName) -> BTreeSet<CommitId> {
        self.target_chain(target)
            .into_iter()
            .flat_map(TargetChain::chain)
            .flat_map(|step| [step.onto, step.commit])
            .collect()
    }

    /// Whether the move written by `event` lost a fork of its branch: it is not on the chain, nor
    /// the same move as one on it, nor one from a commit to itself.
    pub fn move_lost(&self, event: EventId) -> bool {
        self.target_chains()
            .any(|chain| chain.lost().contains(&event))
    }

    /// The moves that lost a fork of their branch, of any target as `device` moved it.
    pub fn lost_moves(&self, device: DeviceKey) -> impl Iterator<Item = &TargetMove> {
        self.target_chains().flat_map(move |chain| {
            let lost = chain.lost();
            chain
                .moves()
                .filter(move |step| step.device == device && lost.contains(&step.event()))
        })
    }

    /// The items done whose merge lost a fork, that the daemon on `device` moves back to `review`,
    /// where they wait for their merge again: those whose merge it made, those of a device of its
    /// principal that is gone, as `presence` says at `now_ms`, which may never return to, and those
    /// of any device that was removed. Only the latest merge of an item counts, so an item merged
    /// again since stays done.
    pub fn lost_merges(&self, device: DeviceKey, presence: &Presence, now_ms: u64) -> Vec<TaskId> {
        let (principal, lease) = (self.principal_of(&device), self.lease());
        let sends_back = |maker: DeviceKey| {
            maker == device
                || self.is_removed(maker)
                || (principal.is_some()
                    && self.principal_of(&maker) == principal
                    && presence.gone(maker, lease, now_ms))
        };
        self.live_tasks()
            .filter(|live| live.state() == TaskState::Done)
            .filter(|live| {
                live.all_merges()
                    .max_by_key(|merge| merge.stamp)
                    .filter(|latest| latest.lost)
                    .and_then(|latest| {
                        self.target_moves(&latest.target)
                            .find(|step| step.event() == latest.stamp.id)
                    })
                    .is_some_and(|step| sends_back(step.device))
            })
            .map(|live| live.id())
            .collect()
    }

    /// The pushes of `principal` to a target that lost a fork, the latest of each of its devices to
    /// each branch: their commits are not in the target, and wait for the principal to rebase them
    /// onto it and push again. One is gone once a later push to the branch from that device is on
    /// its chain.
    pub fn lost_pushes(&self, principal: PrincipalKey) -> Vec<TargetMove> {
        self.target_chains()
            .flat_map(|chain| {
                let mut latest: BTreeMap<DeviceKey, &TargetMove> = BTreeMap::new();
                for step in chain.moves() {
                    if step.cause != MoveCause::Push
                        || self.principal_of(&step.device) != Some(principal)
                    {
                        continue;
                    }
                    latest
                        .entry(step.device)
                        .and_modify(|later| {
                            if step.stamp > later.stamp {
                                *later = step;
                            }
                        })
                        .or_insert(step);
                }
                let lost = chain.lost();
                latest
                    .into_values()
                    .filter(move |step| lost.contains(&step.event()))
            })
            .cloned()
            .collect()
    }

    /// The commit of the chain that `push`, which lost a fork, went on from, below every lost move
    /// it was made on top of: the commits after it are not in the target.
    pub fn lost_from(&self, push: &TargetMove) -> CommitId {
        let on_chain = self.chain_commits(&push.target);
        let mut from = push;
        // Each step goes to an earlier move, so this ends also where moves go round in a circle.
        while !on_chain.contains(&from.onto)
            && let Some(below) = self
                .target_moves(&push.target)
                .filter(|step| step.commit == from.onto && step.stamp < from.stamp)
                .max_by_key(|step| step.stamp)
        {
            from = below;
        }
        from.onto
    }

    /// Whether `device` meets the policy's `[merge] requires` with its hardware and was not removed,
    /// so that it may claim merges and make them.
    pub fn may_merge(&self, device: DeviceKey) -> bool {
        if self.is_removed(device) {
            return false;
        }
        let Some(policy) = self.policy().map(|document| &document.policy) else {
            return false;
        };
        if policy.merge.requires.is_empty() {
            return true;
        }
        let Some(profile) = self.device_profile(device) else {
            return false;
        };
        let hardware = profile.hardware_requirements();
        policy
            .merge
            .requires
            .iter()
            .all(|requirement| hardware.contains(requirement))
    }
}
