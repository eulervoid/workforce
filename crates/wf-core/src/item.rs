//! The item model: an item, and its kind, a task worked on by sessions, reviewed and merged.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Priority {
    P0,
    P1,
    P2,
    P3,
}

impl Priority {
    /// What `wf task add` gives an item when none is asked for.
    pub const DEFAULT: Priority = Priority::P2;
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("priority must be one of P0, P1, P2, P3")]
pub struct PriorityError;

impl fmt::Display for Priority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Priority::P0 => "P0",
            Priority::P1 => "P1",
            Priority::P2 => "P2",
            Priority::P3 => "P3",
        })
    }
}

impl FromStr for Priority {
    type Err = PriorityError;

    fn from_str(text: &str) -> Result<Self, PriorityError> {
        match text.to_ascii_uppercase().as_str() {
            "P0" => Ok(Priority::P0),
            "P1" => Ok(Priority::P1),
            "P2" => Ok(Priority::P2),
            "P3" => Ok(Priority::P3),
            _ => Err(PriorityError),
        }
    }
}

/// The state of an item, as the log stores it. Built-in behaviour keys on it; what a principal is
/// shown is [`ShownState`](crate::shown::ShownState).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TaskState {
    /// Exists but is not actionable: nothing starts it.
    Draft,
    /// Actionable: ready once its dependencies are done.
    Open,
    /// A session works on it.
    Active,
    /// The work is submitted and waits for its review steps or, once they approved it or when it
    /// needs none, for its merge. Which of the two follows from the verdicts, the submitted commit
    /// and the policy ([`ReviewStatus`](crate::review::ReviewStatus)), so the log does not say it;
    /// it is shown as `review` or `merging`.
    Review,
    /// Finished; satisfies dependents.
    Done,
    /// Finished without success; strands dependents.
    Cancelled,
}

impl TaskState {
    /// Every state, in the order they are listed and grouped in.
    pub const ALL: [TaskState; 6] = [
        TaskState::Draft,
        TaskState::Open,
        TaskState::Active,
        TaskState::Review,
        TaskState::Done,
        TaskState::Cancelled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            TaskState::Draft => "draft",
            TaskState::Open => "open",
            TaskState::Active => "active",
            TaskState::Review => "review",
            TaskState::Done => "done",
            TaskState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        match self {
            TaskState::Done | TaskState::Cancelled => true,
            TaskState::Draft | TaskState::Open | TaskState::Active | TaskState::Review => false,
        }
    }
}

impl fmt::Display for TaskState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("`{0}` is not a state; one of draft, open, active, review, done, cancelled")]
pub struct TaskStateError(pub String);

impl FromStr for TaskState {
    type Err = TaskStateError;

    fn from_str(text: &str) -> Result<Self, TaskStateError> {
        TaskState::ALL
            .into_iter()
            .find(|state| state.name() == text)
            .ok_or_else(|| TaskStateError(text.to_string()))
    }
}

/// By name, in every encoding, as events write states.
impl Serialize for TaskState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for TaskState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// The state of a bundle. It gates the bundle's members and never moves them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BundleState {
    /// Being planned: its open members are held.
    Draft,
    /// Running: its members go as their own state and readiness say.
    Open,
    /// Finished: its open members are held, and flagged.
    Done,
    /// Dropped: its open members are held, and flagged.
    Cancelled,
}

impl BundleState {
    /// Every state, in the order they are listed in.
    pub const ALL: [BundleState; 4] = [
        BundleState::Draft,
        BundleState::Open,
        BundleState::Done,
        BundleState::Cancelled,
    ];

    pub fn name(self) -> &'static str {
        match self {
            BundleState::Draft => "draft",
            BundleState::Open => "open",
            BundleState::Done => "done",
            BundleState::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        match self {
            BundleState::Done | BundleState::Cancelled => true,
            BundleState::Draft | BundleState::Open => false,
        }
    }
}

impl fmt::Display for BundleState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("`{0}` is not a state of a bundle; one of draft, open, done, cancelled")]
pub struct BundleStateError(pub String);

impl FromStr for BundleState {
    type Err = BundleStateError;

    fn from_str(text: &str) -> Result<Self, BundleStateError> {
        BundleState::ALL
            .into_iter()
            .find(|state| state.name() == text)
            .ok_or_else(|| BundleStateError(text.to_string()))
    }
}

/// By name, in every encoding, as for [`TaskState`].
impl Serialize for BundleState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl<'de> Deserialize<'de> for BundleState {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

use std::collections::{BTreeMap, BTreeSet};

use crate::body::{Body, Step, StepId};
use crate::crdt::{AddWinsSet, Lww, Stamp};
use crate::event::{CheckRun, CommentKind};
use crate::hlc::Hlc;
use crate::id::{BundleId, CommentId, EventId, HashId, ItemId, SessionId, TaskId};
use crate::identity::{Actor, DeviceKey, PrincipalKey};
use crate::name::{Label, RecoveryLevelName, Requirement, ReviewLevelName};
use crate::policy::{BranchName, Policy};
use crate::refs::Token;
use crate::session::{CommitId, EndReason, Session, Verdict};

/// What the fold keeps of a comment. The text stays in the log and is loaded on demand by id;
/// the fold keeps who wrote it, what it holds up and the tokens found in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    pub kind: CommentKind,
    pub by: Actor,
    pub at: Hlc,
    /// The step it is about. It may no longer exist in the body.
    pub step: Option<StepId>,
    pub tokens: Vec<Token>,
    /// The earliest comment that resolved this blocker or change request.
    pub(crate) resolved: Option<Resolved>,
}

/// A blocker or change request was resolved by a later comment. Resolving is grow-only; of
/// concurrent resolutions the earliest by stamp counts, so every peer shows the same one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub by: CommentId,
    pub(crate) stamp: Stamp,
}

impl Comment {
    pub fn resolved(&self) -> Option<Resolved> {
        self.resolved
    }

    /// Whether this is a blocker or change request that nothing has resolved yet.
    pub fn is_open(&self) -> bool {
        self.kind.is_resolvable() && self.resolved.is_none()
    }

    /// The session that wrote it, when an agent did: a report on the work of that session.
    pub fn session(&self) -> Option<SessionId> {
        match self.by {
            Actor::Agent { session, .. } => Some(session),
            Actor::Principal(_) | Actor::Daemon(_) => None,
        }
    }
}

/// A verdict on one commit of an item, by a review session or the principal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub commit: Option<CommitId>,
    pub verdict: Verdict,
    pub by: Actor,
    /// See [`crate::event::Reviewed::round_limit_reached`].
    pub round_limit_reached: Option<u32>,
    pub(crate) stamp: Stamp,
}

/// A commit of the item that went into a target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merge {
    /// What was reviewed.
    pub reviewed: CommitId,
    /// The last commit the target branch got for it: the merge commit, the squashed one, or the
    /// last of the agent's.
    pub commit: CommitId,
    /// The tip of the target it went onto, so that `onto..commit` is all the target got for it.
    /// `None` when the merge did not move the target, as one the origin made.
    pub onto: Option<CommitId>,
    /// The branch it went into.
    pub target: BranchName,
    /// Whether it moved the target on a fork that lost ([`crate::target`]): the work is not in the
    /// target, and waits for its merge again.
    pub(crate) lost: bool,
    pub(crate) stamp: Stamp,
}

impl Merge {
    /// When the merge was recorded.
    pub fn merged_at(&self) -> Hlc {
        self.stamp.hlc
    }

    pub fn lost(&self) -> bool {
        self.lost
    }
}

/// A device's claim on the merge of a reviewed commit of the item.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeClaim {
    /// The reviewed commit.
    pub commit: CommitId,
    pub device: DeviceKey,
    pub(crate) stamp: Stamp,
}

impl MergeClaim {
    pub fn event(&self) -> EventId {
        self.stamp.id
    }
}

/// Where a reference or mention was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WrittenIn {
    Body,
    Comment(CommentId),
}

/// The body of an item, with who wrote it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WrittenBody {
    pub(crate) body: Body,
    pub(crate) by: Actor,
}

/// What every item has, whatever its kind: the title, the body with its references and mentions,
/// the comments, what each principal marked read, and when each principal last acted on it. Registers
/// merge by [`Stamp`]; see `crdt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Item {
    pub(crate) id: ItemId,
    pub(crate) author: Actor,
    pub(crate) created: Hlc,
    pub(crate) updated: Hlc,
    pub(crate) title: Lww<String>,
    pub(crate) body: Lww<WrittenBody>,
    pub(crate) archived: Lww<Option<Hlc>>,
    pub(crate) comments: BTreeMap<CommentId, Comment>,
    /// When each principal last did something to the item. Any of them starts its recovery level
    /// again; only the mentioned one answers a mention.
    pub(crate) touched: BTreeMap<PrincipalKey, Hlc>,
    /// Per principal, the latest comment, by its stamp, up to which they marked the mentions on the
    /// item read. Later of two marks wins, so each only moves on.
    pub(crate) mentions_read: BTreeMap<PrincipalKey, (Hlc, CommentId)>,
    /// The principals who marked the item read as a draft. It only grows: read is for good.
    pub(crate) draft_read: BTreeSet<PrincipalKey>,
}

impl Item {
    pub(crate) fn new(id: ItemId, author: Actor, stamp: Stamp, title: &str, body: &str) -> Self {
        let touched = match &author {
            Actor::Principal(principal) => BTreeMap::from([(*principal, stamp.hlc)]),
            Actor::Agent { .. } | Actor::Daemon(_) => BTreeMap::new(),
        };
        let body = WrittenBody {
            body: body_of(body),
            by: author.clone(),
        };
        Self {
            id,
            author,
            created: stamp.hlc,
            updated: stamp.hlc,
            title: Lww::new(title.to_string(), stamp),
            body: Lww::new(body, stamp),
            archived: Lww::new(None, stamp),
            comments: BTreeMap::new(),
            touched,
            mentions_read: BTreeMap::new(),
            draft_read: BTreeSet::new(),
        }
    }

    pub fn id(&self) -> ItemId {
        self.id
    }

    pub fn author(&self) -> &Actor {
        &self.author
    }

    pub fn created(&self) -> Hlc {
        self.created
    }

    pub fn updated(&self) -> Hlc {
        self.updated
    }

    pub fn title(&self) -> &str {
        self.title.value()
    }

    /// The body as it was written, without the ticks of a task's steps.
    pub fn written_body(&self) -> &Body {
        &self.body.value().body
    }

    pub fn body_tokens(&self) -> &Vec<Token> {
        self.body.value().body.tokens()
    }

    /// The event that wrote the body as it is: the creation of the item, or the edit that won.
    pub fn body_version(&self) -> EventId {
        self.body.stamp().id
    }

    /// Who wrote the body as it is.
    pub fn body_by(&self) -> &Actor {
        &self.body.value().by
    }

    pub fn archived_at(&self) -> Option<Hlc> {
        *self.archived.value()
    }

    pub fn comments(&self) -> &BTreeMap<CommentId, Comment> {
        &self.comments
    }

    /// The blockers and change requests nothing has resolved yet, oldest first.
    pub fn open_comments(&self) -> Vec<(CommentId, &Comment)> {
        let mut open: Vec<(CommentId, &Comment)> = self
            .comments
            .iter()
            .filter(|(_, comment)| comment.is_open())
            .map(|(id, comment)| (*id, comment))
            .collect();
        open.sort_by_key(|(id, comment)| (comment.at, *id));
        open
    }

    /// When a principal, any of them, last did something to the item: created, edited, moved,
    /// linked, archived or commented on it, or gave a verdict.
    pub fn principal_touched(&self) -> Option<Hlc> {
        self.touched.values().copied().max()
    }

    /// When `principal` last did something to the item, as [`Item::principal_touched`].
    pub fn touched_by(&self, principal: PrincipalKey) -> Option<Hlc> {
        self.touched.get(&principal).copied()
    }

    /// Whether `principal` marked the mentions on the item read up to the comment written at `at`
    /// as `comment`, or one after it.
    pub fn mention_read(&self, principal: PrincipalKey, at: Hlc, comment: CommentId) -> bool {
        self.mentions_read
            .get(&principal)
            .is_some_and(|read| (at, comment) <= *read)
    }

    /// Whether `principal` marked the item read as a draft.
    pub fn draft_read_by(&self, principal: PrincipalKey) -> bool {
        self.draft_read.contains(&principal)
    }

    pub(crate) fn touch(&mut self, stamp: Stamp, actor: &Actor) {
        self.updated = self.updated.max(stamp.hlc);
        if let Actor::Principal(principal) = actor {
            let touched = self.touched.entry(*principal).or_insert(stamp.hlc);
            *touched = (*touched).max(stamp.hlc);
        }
    }

    /// `principal` marked the mentions read up to the comment written at `at` as `comment`.
    pub(crate) fn mark_mentions_read(
        &mut self,
        principal: PrincipalKey,
        at: Hlc,
        comment: CommentId,
    ) {
        let read = self.mentions_read.entry(principal).or_insert((at, comment));
        *read = (*read).max((at, comment));
    }
}

/// What may move a task to another state. Whether it counts depends on the moves before it and on
/// how the sessions of the task ended ([`Task::settle_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StateMove {
    /// An event of the log moves it.
    Moved {
        to: TaskState,
        /// The session it was made for, or whose verdict it is.
        by_session: Option<SessionId>,
    },
    /// A device that worked on it was removed: the task is open again if that left it to nobody.
    WorkerRemoved,
}

/// A folded task: the item, and what work on it needs. Registers merge by [`Stamp`], sets are
/// add-wins; see `crdt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub(crate) item: Item,
    /// Ticks of steps. One counts only while it is newer than the body it was made against.
    pub(crate) step_marks: BTreeMap<StepId, Lww<bool>>,
    /// What the moves that count leave it in, and the last of them ([`Task::settle_state`]).
    pub(crate) state: Lww<TaskState>,
    /// Every move the log names, the creation first.
    pub(crate) moves: BTreeMap<Stamp, StateMove>,
    pub(crate) priority: Lww<Option<Priority>>,
    pub(crate) review: Lww<Option<ReviewLevelName>>,
    pub(crate) recovery: Lww<Option<RecoveryLevelName>>,
    pub(crate) labels: AddWinsSet<Label>,
    pub(crate) requires: AddWinsSet<Requirement>,
    pub(crate) depends_on: AddWinsSet<TaskId>,
    pub(crate) verdicts: BTreeMap<EventId, Review>,
    pub(crate) merges: BTreeMap<EventId, Merge>,
    pub(crate) merge_claims: BTreeMap<EventId, MergeClaim>,
    /// What each run of the checks on the merge of its work took, by the event that says it.
    pub(crate) check_runs: BTreeMap<EventId, CheckRun>,
    /// The bundle it is in, if any.
    pub(crate) bundle: Lww<Option<BundleId>>,
    pub(crate) target: Lww<Option<BranchName>>,
}

impl Task {
    /// The open blockers that hold the task up, oldest first: none once it is done or cancelled,
    /// where an answer changes nothing. They stay open, and hold it up again if it is reopened.
    pub fn standing_blockers(&self) -> Vec<(CommentId, &Comment)> {
        if self.state().is_terminal() {
            return Vec::new();
        }
        let mut blockers = self.item.open_comments();
        blockers.retain(|(_, comment)| comment.kind == CommentKind::Blocker);
        blockers
    }

    /// Whether a blocker holds up the work on the task ([`Task::standing_blockers`]).
    pub fn is_held_up(&self) -> bool {
        !self.standing_blockers().is_empty()
    }

    /// What it shares with every item: title, body, comments, marks.
    pub fn item(&self) -> &Item {
        &self.item
    }

    pub fn id(&self) -> TaskId {
        TaskId::from_bytes(*self.item.id.as_bytes())
    }

    pub fn author(&self) -> &Actor {
        &self.item.author
    }

    pub fn created(&self) -> Hlc {
        self.item.created
    }

    pub fn updated(&self) -> Hlc {
        self.item.updated
    }

    pub fn title(&self) -> &str {
        self.item.title()
    }

    /// The order of `wf task list`: by priority, `P0` first and tasks without one last, then by
    /// creation.
    pub fn cmp_by_priority(&self, other: &Task) -> std::cmp::Ordering {
        let key = |task: &Task| {
            (
                task.priority().is_none(),
                task.priority(),
                task.created(),
                task.id(),
            )
        };
        key(self).cmp(&key(other))
    }

    /// The body with the steps ticked as of the latest ticks.
    pub fn body(&self) -> Body {
        let body_stamp = self.item.body.stamp();
        self.item.written_body().clone().with_done(|step| {
            self.step_marks
                .get(&step)
                .filter(|mark| mark.stamp() > body_stamp)
                .map(|mark| *mark.value())
        })
    }

    /// The steps of the body ticked as of the latest ticks, without copying the body.
    pub fn steps(&self) -> impl Iterator<Item = Step<'_>> {
        let body_stamp = self.item.body.stamp();
        self.item.written_body().steps().map(move |step| Step {
            done: self
                .step_marks
                .get(&step.id)
                .filter(|mark| mark.stamp() > body_stamp)
                .map_or(step.done, |mark| *mark.value()),
            ..step
        })
    }

    pub fn step(&self, id: StepId) -> Option<Step<'_>> {
        self.steps().find(|step| step.id == id)
    }

    pub fn priority(&self) -> Option<Priority> {
        *self.priority.value()
    }

    /// The review level the task needs, if any.
    pub fn review_level(&self) -> Option<&ReviewLevelName> {
        self.review.value().as_ref()
    }

    /// The recovery level the task names, if any.
    pub fn recovery_level(&self) -> Option<&RecoveryLevelName> {
        self.recovery.value().as_ref()
    }

    pub fn labels(&self) -> &AddWinsSet<Label> {
        &self.labels
    }

    pub fn requires(&self) -> &AddWinsSet<Requirement> {
        &self.requires
    }

    pub fn depends_on(&self) -> &AddWinsSet<TaskId> {
        &self.depends_on
    }

    /// The bundle the task is in, if any.
    pub fn bundle(&self) -> Option<BundleId> {
        *self.bundle.value()
    }

    /// The target the task names for itself, if any. What its work goes into is
    /// [`State::target_of`](crate::state::State::target_of).
    pub fn own_target(&self) -> Option<&BranchName> {
        self.target.value().as_ref()
    }

    pub fn verdicts(&self) -> &BTreeMap<EventId, Review> {
        &self.verdicts
    }

    /// The merges of the task's work that are in the target branch: those that did not lose a
    /// fork of it.
    pub fn merges(&self) -> impl Iterator<Item = &Merge> {
        self.merges.values().filter(|merge| !merge.lost)
    }

    /// What each run of the checks on the merge of the task's work took, in no particular order.
    pub fn check_runs(&self) -> impl Iterator<Item = &CheckRun> {
        self.check_runs.values()
    }

    /// Every merge of the task's work the log names, those that lost a fork of the target too.
    pub fn all_merges(&self) -> impl Iterator<Item = &Merge> {
        self.merges.values()
    }

    /// The latest merge of the task's work into the target branch, if any.
    pub fn latest_merge(&self) -> Option<&Merge> {
        self.merges().max_by_key(|merge| merge.stamp)
    }

    /// The claims of devices on the merge of the task's work.
    pub fn merge_claims(&self) -> impl Iterator<Item = &MergeClaim> {
        self.merge_claims.values()
    }

    /// The review level the task needs: its own, else the policy's for tasks.
    pub fn effective_review_level<'a>(&'a self, policy: &'a Policy) -> &'a ReviewLevelName {
        self.review_level().unwrap_or(&policy.tasks.review)
    }

    /// The recovery level of the task: its own, else the policy's for tasks.
    pub fn effective_recovery_level<'a>(&'a self, policy: &'a Policy) -> &'a RecoveryLevelName {
        self.recovery_level().unwrap_or(&policy.tasks.recovery)
    }

    /// When the task last changed state.
    pub fn moved(&self) -> Stamp {
        self.state.stamp()
    }

    /// Takes in a move, and works out anew which state the task is in.
    pub(crate) fn record_move(
        &mut self,
        moved: StateMove,
        stamp: Stamp,
        sessions: &BTreeMap<SessionId, Session>,
    ) {
        self.moves.insert(stamp, moved);
        self.settle_state(sessions);
    }

    /// Works out the state from the moves, in the order of their stamps, so that it does not
    /// depend on the order they arrived in. The last one wins, but for two kinds of moves of
    /// sessions, which a device makes that has not heard what the others did meanwhile:
    ///
    /// - one made after another device took the session over;
    /// - one of a finished or cancelled task: only a principal or the daemon, for no session,
    ///   opens it again.
    ///
    /// The removal of a device opens the task if its work was cut short there: the task is active
    /// and no other work session holds it, or a session that the removal ended had moved it to
    /// review, and never said what it submits.
    pub(crate) fn settle_state(&mut self, sessions: &BTreeMap<SessionId, Session>) {
        let mut state = self.state.clone();
        let mut last_moved_by = None;
        // The creation is among them and counts, so nothing before it does.
        for (stamp, moved) in &self.moves {
            let (to, by_session) = match *moved {
                StateMove::Moved { to, by_session } => {
                    let counts = by_session.is_none_or(|session| {
                        !state.value().is_terminal()
                            && !sessions
                                .get(&session)
                                .is_some_and(|session| session.taken_over_before(*stamp))
                    });
                    if !counts {
                        continue;
                    }
                    (to, by_session)
                }
                StateMove::WorkerRemoved => {
                    let cut_short = match state.value() {
                        TaskState::Active => !sessions.values().any(|session| {
                            session.task() == self.id() && session.holds_work_at(*stamp)
                        }),
                        TaskState::Review => last_moved_by
                            .and_then(|session| sessions.get(&session)?.ended())
                            .is_some_and(|ended| ended.reason == EndReason::DeviceRemoved),
                        TaskState::Draft
                        | TaskState::Open
                        | TaskState::Done
                        | TaskState::Cancelled => false,
                    };
                    if !cut_short {
                        continue;
                    }
                    (TaskState::Open, None)
                }
            };
            state = Lww::new(to, *stamp);
            last_moved_by = by_session;
        }
        self.state = state;
    }

    /// Whether submitted work waits for review steps before it is done.
    pub fn needs_review(&self, policy: &Policy) -> bool {
        policy
            .review_level(self.effective_review_level(policy))
            .is_some_and(|level| !level.steps.is_empty())
    }

    pub fn state(&self) -> TaskState {
        *self.state.value()
    }

    pub(crate) fn new(
        id: TaskId,
        author: Actor,
        stamp: Stamp,
        created: &crate::event::TaskCreated,
    ) -> Self {
        let mut labels = AddWinsSet::default();
        for label in &created.labels {
            labels.add(label.clone(), stamp);
        }
        let mut requires = AddWinsSet::default();
        for requirement in &created.requires {
            requires.add(requirement.clone(), stamp);
        }
        let mut depends_on = AddWinsSet::default();
        for target in &created.depends_on {
            depends_on.add(*target, stamp);
        }
        Self {
            item: Item::new(id.into(), author, stamp, &created.title, &created.body),
            step_marks: BTreeMap::new(),
            state: Lww::new(created.state, stamp),
            moves: BTreeMap::from([(
                stamp,
                StateMove::Moved {
                    to: created.state,
                    by_session: None,
                },
            )]),
            priority: Lww::new(created.priority, stamp),
            review: Lww::new(created.review.clone(), stamp),
            recovery: Lww::new(created.recovery.clone(), stamp),
            labels,
            requires,
            depends_on,
            verdicts: BTreeMap::new(),
            merges: BTreeMap::new(),
            merge_claims: BTreeMap::new(),
            check_runs: BTreeMap::new(),
            bundle: Lww::new(created.bundle, stamp),
            target: Lww::new(created.target.clone(), stamp),
        }
    }
}

/// A folded bundle: the item, its priority and its state. It holds no list of its members: a
/// task names its bundle.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bundle {
    pub(crate) item: Item,
    pub(crate) state: Lww<BundleState>,
    pub(crate) priority: Lww<Option<Priority>>,
    pub(crate) target: Lww<Option<BranchName>>,
}

impl Bundle {
    pub(crate) fn new(
        id: BundleId,
        author: Actor,
        stamp: Stamp,
        created: &crate::event::BundleCreated,
    ) -> Self {
        Self {
            item: Item::new(id.into(), author, stamp, &created.title, &created.body),
            state: Lww::new(created.state, stamp),
            priority: Lww::new(created.priority, stamp),
            target: Lww::new(created.target.clone(), stamp),
        }
    }

    /// What it shares with every item: title, body, comments, marks.
    pub fn item(&self) -> &Item {
        &self.item
    }

    pub fn id(&self) -> BundleId {
        BundleId::from_bytes(*self.item.id.as_bytes())
    }

    pub fn title(&self) -> &str {
        self.item.title()
    }

    pub fn created(&self) -> Hlc {
        self.item.created
    }

    pub fn state(&self) -> BundleState {
        *self.state.value()
    }

    pub fn priority(&self) -> Option<Priority> {
        *self.priority.value()
    }

    /// The target of its tasks that name none of their own, if it names one.
    pub fn target(&self) -> Option<&BranchName> {
        self.target.value().as_ref()
    }

    /// When the bundle last changed state.
    pub fn moved(&self) -> Stamp {
        self.state.stamp()
    }

    /// The order of `wf bundle list`, as [`Task::cmp_by_priority`].
    pub fn cmp_by_priority(&self, other: &Bundle) -> std::cmp::Ordering {
        let key = |bundle: &Bundle| {
            (
                bundle.priority().is_none(),
                bundle.priority(),
                bundle.created(),
                bundle.id(),
            )
        };
        key(self).cmp(&key(other))
    }
}

/// What the fold makes of body text. Authors cannot write a body with duplicate steps, so one
/// that has them comes from a peer that does not check; its steps stay plain markdown.
pub(crate) fn body_of(text: &str) -> Body {
    Body::parse(text).unwrap_or_else(|_| Body::plain(text))
}

/// The few fields kept visible for an archived task.
#[derive(Clone, Copy, Debug)]
pub struct ArchivedStub<'a> {
    task: &'a Task,
    archived_at: Hlc,
}

impl<'a> ArchivedStub<'a> {
    pub fn id(&self) -> TaskId {
        self.task.id()
    }

    pub fn title(&self) -> &'a str {
        self.task.title()
    }

    pub fn archived_at(&self) -> Hlc {
        self.archived_at
    }

    pub fn state(&self) -> TaskState {
        self.task.state()
    }
}

/// A task as most code reads it. An archived one is only a stub, so that nothing works on it by
/// accident; [`State::task_including_archived`](crate::state::State::task_including_archived) has
/// all of it.
#[derive(Clone, Copy, Debug)]
pub enum TaskEntry<'a> {
    Live(&'a Task),
    Archived(ArchivedStub<'a>),
}

impl<'a> TaskEntry<'a> {
    pub fn of(task: &'a Task) -> Self {
        match task.item.archived_at() {
            Some(archived_at) => TaskEntry::Archived(ArchivedStub { task, archived_at }),
            None => TaskEntry::Live(task),
        }
    }

    pub fn id(&self) -> TaskId {
        match self {
            TaskEntry::Live(task) => task.id(),
            TaskEntry::Archived(stub) => stub.id(),
        }
    }

    pub fn title(&self) -> &'a str {
        match self {
            TaskEntry::Live(task) => task.title(),
            TaskEntry::Archived(stub) => stub.title(),
        }
    }

    pub fn state(&self) -> TaskState {
        match self {
            TaskEntry::Live(task) => task.state(),
            TaskEntry::Archived(stub) => stub.state(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_parses_case_insensitively() {
        assert_eq!("p1".parse(), Ok(Priority::P1));
        assert_eq!("P3".parse(), Ok(Priority::P3));
        assert_eq!("P9".parse::<Priority>(), Err(PriorityError));
        assert_eq!(Priority::P0.to_string(), "P0");
    }

    #[test]
    fn states_parse_by_their_names() {
        assert!("in_progress".parse::<TaskState>().is_err());
        assert_eq!("cancelled".parse(), Ok(TaskState::Cancelled));
    }
}
