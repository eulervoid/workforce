//! Admission rules.
//!
//! [`State::receive`] enforces what can be decided from an event's causal past alone: signatures,
//! feed continuity, authorship and authority. Rules that depend on the current policy or on the
//! state of an item (`check_policy`) are applied by the author before signing. Peers do not
//! re-check them, because a concurrent policy change would make acceptance depend on arrival
//! order; the fold keeps such events.

use std::collections::{BTreeSet, VecDeque};

use serde::Serialize;

use crate::body::{Body, BodyError, StepId};
use crate::event::{
    AgentDefined, BundleChange, Change, CheckStage, CommentKind, DeviceRemoved, EVENT_VERSION,
    Event, EventBody, Genesis, InviteKind, MAX_EVENT_LEN, MemberAccepted, MemberRemoved,
    OwnerAdded, OwnerRemoved, TaskCreated, TaskEdited, TaskLinked, TaskMoved,
};
use crate::hlc::HLC_TOLERANCE_MS;
use crate::hold::HoldScope;
use crate::id::{BundleId, CommentId, EventId, HashId, ItemId, SessionId, TaskId, WorkforceId};
use crate::identity::{Actor, AgentId, DeviceKey, PrincipalKey, Role, Signed};
use crate::item::{BundleState, Task, TaskState};
use crate::name::{Handle, RecoveryLevelName, ReviewLevelName};
use crate::policy::BranchName;
use crate::remedy::{Remedy, Step};
use crate::review::ReviewStatus;
use crate::session::{AgentRole, EndReason, SessionRole, Verdict};
use crate::state::{
    Disposition, ForkState, Invite, Joined, MAX_PENDING, MAX_PENDING_BINDINGS, Origin, PendingOn,
    Received, State, Trust, Workforce,
};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GenesisError {
    #[error("the workforce needs a name")]
    EmptyName,
    #[error("the signing device is not a device of the founder")]
    AuthorNotFounderDevice,
    #[error("the actor is not the founder")]
    ActorNotFounder,
    #[error("the genesis statement is not signed by the founder")]
    NotSignedByFounder,
    #[error("principal {0} is seeded twice")]
    DuplicatePrincipal(PrincipalKey),
    #[error("handle `{0}` is used twice")]
    DuplicateHandle(String),
    #[error("device {0} is bound to two principals")]
    DuplicateDevice(DeviceKey),
    #[error("a fork names the heads of the workforce it was forked from")]
    EmptyForkPoint,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Invalid {
    #[error("unsupported event version {0}")]
    UnsupportedVersion(u16),
    #[error("event is longer than {MAX_EVENT_LEN} bytes")]
    EventTooLarge,
    #[error("event signature is invalid")]
    BadSignature,
    #[error("genesis must not name a workforce")]
    GenesisNamesWorkforce,
    #[error("event does not name a workforce")]
    MissingWorkforce,
    #[error("event belongs to another workforce")]
    WrongWorkforce(WorkforceId),
    #[error("this workforce already has a genesis")]
    DuplicateGenesis,
    #[error("an event of {0} that is not part of the history this fork was made from")]
    NotInForkHistory(WorkforceId),
    #[error("invalid genesis")]
    Genesis(#[from] GenesisError),
    #[error("seq {got} from {author} is not valid here, expected {expected}")]
    UnexpectedSeq {
        author: DeviceKey,
        expected: u64,
        got: u64,
    },
    #[error("`prev` is not the event of {author} with the previous seq")]
    PrevMismatch { author: DeviceKey },
    #[error("hlc is not greater than the hlc of the events it follows")]
    HlcNotAfterParents,
    #[error("hlc has a wall time or counter at its maximum")]
    HlcAtMaximum,
    #[error("hlc is more than {tolerance_ms} ms ahead of this device's clock; it is refused for now and accepted when offered again once the clock has caught up", tolerance_ms = HLC_TOLERANCE_MS)]
    HlcInFuture,
    #[error("device {0} is not bound to a member")]
    UnknownDevice(DeviceKey),
    #[error("the actor is not the principal of the signing device")]
    ActorMismatch,
    #[error("the acting agent is not defined")]
    UnknownAgent,
    #[error("{0} is not a member")]
    NotAMember(PrincipalKey),
    #[error("the invite is not among the parents of the binding")]
    InviteNotInParents,
    #[error("{0} is not an invite")]
    UnknownInvite(EventId),
    #[error("the proof does not come from the invite key for this device")]
    BadInviteProof,
    #[error(
        "{0} is an invite of another kind: a device invite is redeemed by `DeviceBound`, a member invite by `MemberJoined`"
    )]
    InviteOfAnotherKind(EventId),
    #[error("an invite replaces the key {0}, which no event before it removed")]
    ReplacesKeyInUse(PrincipalKey),
    #[error("the new member accepted another invite or for another device")]
    AcceptedForAnotherJoin,
    #[error("{0} is a member already")]
    AlreadyAMember(PrincipalKey),
    #[error("{0} is not an owner")]
    NotOwner(PrincipalKey),
    #[error("the founder cannot be removed")]
    RemovesFounder,
    #[error("members cannot remove themselves")]
    RemovesThemselves,
    #[error("{0} is not the founder, who alone adds and removes owners")]
    NotFounder(PrincipalKey),
    #[error("the role of the founder does not change")]
    ChangesRoleOfFounder,
    #[error("device {0} is of the founder, who alone removes it")]
    RemovesDeviceOfFounder(DeviceKey),
    #[error("the {0} was signed for another event: its hlc is not the hlc of the event")]
    SignedForAnotherEvent(&'static str),
    #[error("the statement was signed for another device to write")]
    SignedForAnotherDevice,
    #[error("a device cannot remove itself")]
    RemovesItself,
    #[error("device {0} is of another member, whose devices only an owner removes")]
    RemovesDeviceOfAnotherMember(DeviceKey),
    #[error("session {0} is of another principal")]
    SessionOfAnotherPrincipal(SessionId),
    #[error("the workforce needs a name")]
    EmptyWorkforceName,
    #[error("principal signature is invalid")]
    BadPrincipalSignature,
    #[error("unknown item {0}")]
    UnknownItem(ItemId),
    #[error("unknown task {0}")]
    UnknownTask(TaskId),
    #[error("unknown bundle {0}")]
    UnknownBundle(BundleId),
    #[error("{0} is not a bundle in the causal past of the event")]
    BundleOutsideCausalPast(BundleId),
    #[error("{0} is not a task in the causal past of the event")]
    TaskOutsideCausalPast(TaskId),
    #[error("{0} is not an item in the causal past of the event")]
    ItemOutsideCausalPast(ItemId),
    #[error("only a principal marks a draft read")]
    DraftReadNotByPrincipal,
    #[error("only a principal moves a bundle")]
    BundleMovedNotByPrincipal,
    #[error(
        "a comment on a bundle is plain, without resolves, a step, lines or a head: blockers, change requests and check failures are about work, which happens on tasks"
    )]
    BundleCommentNotPlain,
    #[error("unknown session {0}")]
    UnknownSession(SessionId),
    #[error("session {0} is of another task")]
    SessionOfAnotherItem(SessionId),
    #[error("session {0} is not a session of this agent on this device")]
    SessionMismatch(SessionId),
    #[error(
        "session {0} runs on another device: only a daemon of its principal ends it, and only as `LeaseExpired`"
    )]
    EndsSessionOfAnotherDevice(SessionId),
    #[error("only the removal of its device ends session {0} as `DeviceRemoved`")]
    EndedByNoRemoval(SessionId),
    #[error(
        "only the device that runs a work session names a head, on a comment on its task or at its end"
    )]
    HeadNotOfItsWorkSession,
    #[error("a task cannot depend on itself")]
    SelfDependency,
    #[error("{0} is not a comment of the item in the causal past of the event")]
    CommentOutsideCausalPast(CommentId),
    #[error("{0} is not a hold in the causal past of the event")]
    UnknownHold(EventId),
    #[error("only the principal of device {0} places or lifts a hold on it")]
    HoldOnAnotherPrincipalsDevice(DeviceKey),
    #[error("too many events are waiting for missing parents")]
    PendingFull,
}

/// Why the local log cannot be replayed past an event.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ReplayError {
    #[error("event {0} comes before one it follows")]
    MissingParent(EventId),
    #[error("event {id} is refused, and nothing can follow it")]
    Refused {
        id: EventId,
        #[source]
        invalid: Invalid,
    },
}

/// The names that would have been accepted, for an error that names one that is not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OneOf(Vec<String>);

impl OneOf {
    pub fn new<Name: std::fmt::Display>(names: impl IntoIterator<Item = Name>) -> Self {
        Self(names.into_iter().map(|name| name.to_string()).collect())
    }
}

impl std::fmt::Display for OneOf {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.is_empty() {
            return formatter.write_str("there are none");
        }
        let names: Vec<String> = self.0.iter().map(|name| format!("`{name}`")).collect();
        write!(formatter, "valid: {}", names.join(", "))
    }
}

/// A dependency between tasks whose work goes into two branches. Boxed in [`PolicyViolation`], which
/// it would make large for every other rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyAcrossTargets {
    pub dependent: TaskId,
    pub dependent_target: BranchName,
    pub dependency: TaskId,
    pub dependency_target: BranchName,
}

/// A rule the author must satisfy before signing, checked against the author's current view.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PolicyViolation {
    #[error("unknown item #{}", .0.short())]
    UnknownItem(ItemId),
    #[error("unknown task #{}", .0.short())]
    UnknownTask(TaskId),
    #[error("unknown bundle #{}", .0.short())]
    UnknownBundle(BundleId),
    #[error("a task is created `open` or `draft`, not `{0}`")]
    CreatedInState(TaskState),
    #[error("a bundle is created `open` or `draft`, not `{0}`")]
    BundleCreatedInState(BundleState),
    #[error("an agent creates a bundle as a draft; the principal opens it")]
    AgentOpensBundle,
    #[error("#{} is archived, so no tasks can be added to it", .0.short())]
    BundleArchived(BundleId),
    #[error("a task needs a priority")]
    PriorityRequired,
    #[error("#{} cannot depend on itself", .0.short())]
    LinkToSelf(TaskId),
    #[error("#{} cannot depend on #{}: that would make a cycle", .from.short(), .to.short())]
    DependencyCycle { from: TaskId, to: TaskId },
    #[error(
        "#{}, whose target is `{}`, cannot depend on #{}, whose target is `{}`: it would start \
         without that work, which does not go into `{}`",
        .0.dependent.short(),
        .0.dependent_target,
        .0.dependency.short(),
        .0.dependency_target,
        .0.dependent_target
    )]
    DependencyAcrossTargets(Box<DependencyAcrossTargets>),
    #[error(
        "a task whose target is `{target}` cannot depend on #{}, whose target is \
         `{dependency_target}`: it would start without that work, which does not go into `{target}`",
        .dependency.short()
    )]
    NewDependencyAcrossTargets {
        target: BranchName,
        dependency: TaskId,
        dependency_target: BranchName,
    },
    #[error(
        "work on #{} has begun on `{from}`, so its target cannot become `{to}`",
        .task.short()
    )]
    TargetOfBegunWork {
        task: TaskId,
        from: BranchName,
        to: BranchName,
    },
    #[error("only done or cancelled tasks can be archived, not a `{state}` one")]
    ArchiveRequiresTerminal { state: TaskState },
    #[error("only done or cancelled bundles can be archived, not a `{state}` one")]
    BundleArchiveRequiresTerminal { state: BundleState },
    #[error("#{} is already archived", .0.short())]
    AlreadyArchived(ItemId),
    #[error("#{} is not archived", .0.short())]
    NotArchived(ItemId),
    #[error(transparent)]
    Body(#[from] BodyError),
    #[error("the task has no step {0}")]
    UnknownStep(StepId),
    #[error("unknown session {}", .0.short())]
    UnknownSession(SessionId),
    #[error("session {} is not live on this device", .0.short())]
    SessionNotLive(SessionId),
    #[error("this device was removed by {by}, so nothing written here counts")]
    AuthorRemoved { by: String },
    #[error("an agent cannot write {0}")]
    AgentCannotWrite(&'static str),
    #[error("a session cannot end another session")]
    SessionEndsAnother,
    #[error("a session cannot move its own task to `done`; it submits the work instead")]
    SessionFinishesItsTask,
    #[error(
        "#{} is held by the live work session {}, so it cannot be opened until that session ends",
        .item.short(),
        .session.short()
    )]
    OpenWhileHeld { item: TaskId, session: SessionId },
    #[error(transparent)]
    NotReviewable(#[from] crate::review::NotReviewable),
    #[error(
        "only a review session of the commit, by an agent that did not do the work, can review as an agent"
    )]
    NotTheReviewer,
    #[error("#{} is not in review, so there is nothing to give a verdict on", .0.short())]
    NotInReview(TaskId),
    #[error("only an agent can escalate a review")]
    PrincipalCannotEscalate,
    #[error("#{} was not submitted at that commit, so a verdict on it counts for nothing", .0.short())]
    StaleReview(TaskId),
    #[error(
        "the verdict on #{} does not say what its review level's `max_rounds` makes of it: whether it sends the work back or waits for the principal", .0.short()
    )]
    WrongRoundLimit(TaskId),
    #[error("there is no review level `{name}`; {valid}")]
    UnknownReviewLevel { name: ReviewLevelName, valid: OneOf },
    #[error("an agent that worked on #{} cannot lower its review level", .0.short())]
    AgentLowersReview(TaskId),
    #[error("there is no recovery level `{name}`; {valid}")]
    UnknownRecoveryLevel {
        name: RecoveryLevelName,
        valid: OneOf,
    },
    #[error(
        "an agent cannot change the recovery level of #{}; the principal decides how much is retried", .0.short()
    )]
    AgentChangesRecovery(TaskId),
    #[error(
        "an agent cannot give a new task a recovery level; the principal decides how much is retried"
    )]
    AgentSetsRecovery,
    #[error("a review session comments on the task, not on its steps")]
    StepInReviewComment,
    #[error(
        "#{} has open change requests", .0.short()
    )]
    OpenChangeRequests(TaskId),
    #[error(
        "requesting changes on #{} needs at least one open change request", .0.short()
    )]
    NoChangeRequests(TaskId),
    #[error("comment {} is not a comment of this item", .0.short())]
    UnknownComment(CommentId),
    #[error("an item needs a title")]
    EmptyTitle,
    #[error("a comment needs text unless it resolves something")]
    EmptyComment,
    #[error("lines {first} to {last} are no lines: they count from 1, the last after the first")]
    NoLines { first: u32, last: u32 },
    #[error("comment {} is not a blocker or change request of this item", .0.short())]
    NotResolvable(CommentId),
    #[error("comment {} is resolved already", .0.short())]
    AlreadyResolved(CommentId),
    #[error("@{0} is taken: a member or an open member invite has it")]
    HandleTaken(Handle),
    #[error(
        "@{0} was a member who was removed, and what they wrote is still under that handle; \
         invite a new member with another one, or with `--replace` if it is them again"
    )]
    HandleOfFormerMember(Handle),
    #[error("the key of {0} is in use; it is replaced once they are removed")]
    ReplacesKeyInUse(String),
    #[error("a device cannot remove itself; remove it from another one")]
    RemovesItself,
    #[error("there is no device {}", .0.fmt_short())]
    UnknownDevice(DeviceKey),
    #[error("device {} is of another member, whose devices only an owner removes", .0.fmt_short())]
    RemovesDeviceOfAnotherMember(DeviceKey),
    #[error("device {} is of an owner, whose devices only they and the founder remove", .0.fmt_short())]
    RemovesDeviceOfOwner(DeviceKey),
    #[error("device {} is removed already", .0.fmt_short())]
    AlreadyRemoved(DeviceKey),
    #[error("{0} is removed already")]
    MemberAlreadyRemoved(String),
    #[error("the founder cannot be removed")]
    RemovesFounder,
    #[error("you cannot remove yourself; another owner can")]
    RemovesThemselves,
    #[error("{0} is an owner, whom only the founder removes")]
    RemovesOwner(String),
    #[error("only an owner {0}")]
    OwnersOnly(&'static str),
    #[error("only the founder adds and removes owners")]
    FounderOnly,
    #[error("the role of the founder does not change")]
    ChangesRoleOfFounder,
    #[error("{} is not a member", .0.fmt_short())]
    NotAMember(PrincipalKey),
    #[error("{} is an owner already", .0.fmt_short())]
    AlreadyOwner(PrincipalKey),
    #[error("{} is not an owner", .0.fmt_short())]
    NotAnOwner(PrincipalKey),
}

impl PolicyViolation {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::BundleArchived(bundle) => Some(Remedy::run(
                "unarchive it first",
                format!("wf bundle unarchive {}", bundle.short()),
            )),
            Self::OpenWhileHeld { item, session } => {
                let item = item.short();
                Some(Remedy::in_order(
                    "open it",
                    [
                        Step::run(
                            format!(
                                "stop the session after its current turn, from any machine, with \
                                 `wf task draft {item}` or `wf task cancel {item}`; or at once, on \
                                 the session's machine, which leaves a blocker on the task"
                            ),
                            format!("wf session stop {}", session.short()),
                        ),
                        Step::run(
                            "open it once the session ended",
                            format!("wf task open {item}"),
                        ),
                    ],
                ))
            }
            Self::NotReviewable(reason) => reason.remedy(),
            Self::OpenChangeRequests(task) => Some(Remedy::run(
                "resolve each first",
                format!("wf comment {} \"...\" --resolve <comment>", task.short()),
            )),
            Self::NoChangeRequests(task) => Some(Remedy::run(
                "write each",
                format!("wf comment {} \"...\" --request-change", task.short()),
            )),
            Self::UnknownItem(_)
            | Self::UnknownTask(_)
            | Self::UnknownBundle(_)
            | Self::CreatedInState(_)
            | Self::BundleCreatedInState(_)
            | Self::AgentOpensBundle
            | Self::PriorityRequired
            | Self::LinkToSelf(_)
            | Self::DependencyCycle { .. }
            | Self::DependencyAcrossTargets(_)
            | Self::NewDependencyAcrossTargets { .. }
            | Self::TargetOfBegunWork { .. }
            | Self::ArchiveRequiresTerminal { .. }
            | Self::BundleArchiveRequiresTerminal { .. }
            | Self::AlreadyArchived(_)
            | Self::NotArchived(_)
            | Self::Body(_)
            | Self::UnknownStep(_)
            | Self::UnknownSession(_)
            | Self::SessionNotLive(_)
            | Self::AuthorRemoved { .. }
            | Self::AgentCannotWrite(_)
            | Self::SessionEndsAnother
            | Self::SessionFinishesItsTask
            | Self::NotTheReviewer
            | Self::NotInReview(_)
            | Self::PrincipalCannotEscalate
            | Self::StaleReview(_)
            | Self::WrongRoundLimit(_)
            | Self::UnknownReviewLevel { .. }
            | Self::AgentLowersReview(_)
            | Self::UnknownRecoveryLevel { .. }
            | Self::AgentChangesRecovery(_)
            | Self::AgentSetsRecovery
            | Self::StepInReviewComment
            | Self::UnknownComment(_)
            | Self::EmptyTitle
            | Self::EmptyComment
            | Self::NoLines { .. }
            | Self::NotResolvable(_)
            | Self::AlreadyResolved(_)
            | Self::HandleTaken(_)
            | Self::RemovesItself
            | Self::UnknownDevice(_)
            | Self::RemovesDeviceOfAnotherMember(_)
            | Self::RemovesDeviceOfOwner(_)
            | Self::AlreadyRemoved(_)
            | Self::MemberAlreadyRemoved(_)
            | Self::RemovesFounder
            | Self::RemovesThemselves
            | Self::RemovesOwner(_)
            | Self::HandleOfFormerMember(_)
            | Self::ReplacesKeyInUse(_)
            | Self::OwnersOnly(_)
            | Self::FounderOnly
            | Self::ChangesRoleOfFounder
            | Self::NotAMember(_)
            | Self::AlreadyOwner(_)
            | Self::NotAnOwner(_) => None,
        }
    }
}

/// Whether the item has an open comment of the kind.
fn has_open(item: &crate::item::Task, kind: CommentKind) -> bool {
    item.item().open_comments().iter().any(|(_, comment)| {
        comment.kind == kind || (kind.is_change_request() && comment.kind.is_change_request())
    })
}

/// Refuses a dependency between tasks of two targets, as `target_of` gives them: the dependent
/// starts on its own target, which never gets the work of the dependency.
fn same_target<'a>(
    dependent: &'a Task,
    dependency: &'a Task,
    target_of: impl Fn(&'a Task) -> &'a BranchName,
) -> Result<(), PolicyViolation> {
    let (dependent_target, dependency_target) = (target_of(dependent), target_of(dependency));
    if dependent_target == dependency_target {
        return Ok(());
    }
    Err(PolicyViolation::DependencyAcrossTargets(Box::new(
        DependencyAcrossTargets {
            dependent: dependent.id(),
            dependent_target: dependent_target.clone(),
            dependency: dependency.id(),
            dependency_target: dependency_target.clone(),
        },
    )))
}

enum Admission {
    Apply(Origin),
    Wait(PendingOn),
    Duplicate,
}

impl State {
    /// Validates and applies an event, or parks it until its parents arrive.
    ///
    /// Events may arrive in any order and any number of times. Errors are about the submitted
    /// event only; previously pending events that become invalid are reported in `rejected`.
    ///
    /// This checks no clock against the device's own, only that no `hlc` is at its maximum; replay
    /// from the store and tests use it. Events from peers go through [`State::receive_at`].
    pub fn receive(&mut self, event: Event, trust: Trust) -> Result<Received, Invalid> {
        self.receive_from(event, trust, u64::MAX)
    }

    /// Like [`State::receive`], and refuses events whose `hlc` is more than [`HLC_TOLERANCE_MS`]
    /// ahead of `now_ms`. Such an event is neither stored nor pending: nothing in the state wakes
    /// it when time passes, so it is offered again by sync once the clock has caught up.
    pub fn receive_at(
        &mut self,
        event: Event,
        trust: Trust,
        now_ms: u64,
    ) -> Result<Received, Invalid> {
        self.receive_from(event, trust, now_ms.saturating_add(HLC_TOLERANCE_MS))
    }

    /// Takes in the next event of the local log, in the order the events were applied. An earlier
    /// version may have admitted it under other rules: an event this version refuses is recorded
    /// without what it says and listed by [`State::refused_events`], so that everything written
    /// after it is still admitted.
    pub fn replay(&mut self, event: &Event) -> Result<(), ReplayError> {
        let id = event.id();
        match self.admit(event, id, Trust::Stored, u64::MAX) {
            Ok(Admission::Apply(origin)) => self.apply(event, id, origin),
            Ok(Admission::Duplicate) => {}
            Ok(Admission::Wait(_)) => return Err(ReplayError::MissingParent(id)),
            // Nothing can follow a refused genesis, or history a fork still needs.
            Err(invalid)
                if matches!(invalid, Invalid::WrongWorkforce(_))
                    || self.workforce.is_none()
                    || self.history_incomplete() =>
            {
                return Err(ReplayError::Refused { id, invalid });
            }
            Err(invalid) => self.record_refused(event, id, crate::error_chain(&invalid)),
        }
        Ok(())
    }

    fn receive_from(
        &mut self,
        event: Event,
        trust: Trust,
        latest_wall_ms: u64,
    ) -> Result<Received, Invalid> {
        let mut received = Received {
            disposition: Disposition::Duplicate,
            applied: Vec::new(),
            rejected: Vec::new(),
        };
        let submitted = event.id();
        if self.pending.events.contains_key(&submitted) {
            return Ok(received);
        }
        let mut queue = VecDeque::from([(submitted, event, trust)]);
        while let Some((id, event, trust)) = queue.pop_front() {
            let is_submitted = id == submitted;
            match self.admit(&event, id, trust, latest_wall_ms) {
                Ok(Admission::Apply(origin)) => {
                    let is_genesis = origin == Origin::Own
                        && matches!(event.content.body, EventBody::Genesis(_));
                    self.apply(&event, id, origin);
                    if is_submitted {
                        received.disposition = Disposition::Applied;
                    }
                    received.applied.push(event);
                    // Pending events were verified when they first arrived.
                    queue.extend(
                        self.pending
                            .release(PendingOn::Event(id))
                            .into_iter()
                            .map(|(id, released)| (id, released, Trust::Stored)),
                    );
                    if is_genesis {
                        queue.extend(
                            self.pending
                                .release(PendingOn::Genesis)
                                .into_iter()
                                .map(|(id, released)| (id, released, Trust::Stored)),
                        );
                    }
                    if origin == Origin::History && !self.history_incomplete() {
                        queue.extend(
                            self.pending
                                .release(PendingOn::History)
                                .into_iter()
                                .map(|(id, released)| (id, released, Trust::Stored)),
                        );
                    }
                }
                Ok(Admission::Wait(waiting)) => {
                    if self.pending.events.len() >= MAX_PENDING {
                        if is_submitted {
                            return Err(Invalid::PendingFull);
                        }
                        received.rejected.push((id, Invalid::PendingFull));
                        continue;
                    }
                    let is_binding = event.content.body.redeemed_invite().is_some();
                    if is_binding && self.pending_bindings() >= MAX_PENDING_BINDINGS {
                        if is_submitted {
                            return Err(Invalid::PendingFull);
                        }
                        received.rejected.push((id, Invalid::PendingFull));
                        continue;
                    }
                    self.pending.insert(waiting, id, event);
                    if is_submitted {
                        received.disposition = Disposition::Pending;
                    }
                }
                Ok(Admission::Duplicate) => {}
                Err(error) if is_submitted => return Err(error),
                Err(error) => received.rejected.push((id, error)),
            }
        }
        Ok(received)
    }

    fn pending_bindings(&self) -> usize {
        self.pending
            .events
            .values()
            .filter(|pending| pending.content.body.redeemed_invite().is_some())
            .count()
    }

    fn admit(
        &self,
        event: &Event,
        id: EventId,
        trust: Trust,
        latest_wall_ms: u64,
    ) -> Result<Admission, Invalid> {
        let content = &event.content;
        if self.index.known.contains_key(&id) {
            return Ok(Admission::Duplicate);
        }
        if content.v != EVENT_VERSION {
            return Err(Invalid::UnsupportedVersion(content.v));
        }
        // Stored events were admitted before; only what comes from outside is held to the cap.
        if trust == Trust::Untrusted
            && event
                .encode()
                .map_or(true, |bytes| bytes.len() > MAX_EVENT_LEN)
        {
            return Err(Invalid::EventTooLarge);
        }
        if trust == Trust::Untrusted && event.verify_signature().is_err() {
            return Err(Invalid::BadSignature);
        }
        // Before anything can park the event, so the descendants of a refused event are refused
        // too. Released events were checked when they arrived and are not judged by a later clock.
        if trust == Trust::Untrusted && event.content.hlc.wall_ms() > latest_wall_ms {
            return Err(Invalid::HlcInFuture);
        }

        let Some(workforce) = &self.workforce else {
            return match (&content.body, content.workforce) {
                (EventBody::Genesis(_), _) => {
                    self.admit_genesis(event, trust)?;
                    Ok(Admission::Apply(Origin::Own))
                }
                (_, None) => Err(Invalid::MissingWorkforce),
                (_, Some(id)) => match self.expected {
                    Some(expected) if expected != id => Err(Invalid::WrongWorkforce(id)),
                    Some(_) | None => Ok(Admission::Wait(PendingOn::Genesis)),
                },
            };
        };

        // The ids of the history of a fork are named by the genesis and the events already taken
        // in, and an event is its own proof that it is the one named: there is nothing else to
        // check, and the rules of the parent were applied when it was written.
        if workforce
            .fork
            .as_ref()
            .and_then(ForkState::wanted)
            .is_some_and(|wanted| wanted.contains(&id))
        {
            Self::check_feed_shape(event)?;
            if !content.hlc.is_admissible() {
                return Err(Invalid::HlcAtMaximum);
            }
            return Ok(Admission::Apply(Origin::History));
        }
        if matches!(content.body, EventBody::Genesis(_)) {
            return Err(Invalid::DuplicateGenesis);
        }
        match content.workforce {
            None => return Err(Invalid::MissingWorkforce),
            Some(id) if id != workforce.id => {
                return Err(match &workforce.fork {
                    Some(fork) if fork.parent() == id => Invalid::NotInForkHistory(id),
                    _ => Invalid::WrongWorkforce(id),
                });
            }
            Some(_) => {}
        }

        // What the devices of a fork write waits until the history it continues has been folded:
        // their feeds and the items they touch are in it.
        if self.history_incomplete() {
            self.check_may_wait_for_history(event)?;
            return Ok(Admission::Wait(PendingOn::History));
        }

        if let Some(missing) = event
            .causal_parents()
            .find(|parent| !self.index.known.contains_key(parent))
        {
            return Ok(Admission::Wait(PendingOn::Event(missing)));
        }

        self.check_feed(event)?;
        self.check_hlc(event)?;
        match &content.body {
            EventBody::DeviceBound(_) => self.check_binding(event)?,
            EventBody::MemberJoined(_) => self.check_member_joined(event, trust)?,
            EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::TaskCreated(_)
            | EventBody::TaskEdited(_)
            | EventBody::TaskMoved(_)
            | EventBody::TaskLinked(_)
            | EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::Commented(_)
            | EventBody::BundleCreated(_)
            | EventBody::BundleEdited(_)
            | EventBody::BundleMoved(_)
            | EventBody::SessionStarted(_)
            | EventBody::SessionEnded(_)
            | EventBody::Reviewed(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::CheckRun(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. } => self.check_author(event)?,
        }
        self.check_body(event, trust)?;
        Ok(Admission::Apply(Origin::Own))
    }

    /// What can be checked about the feed position of an event without any other event: `seq`
    /// counts from 1 and `prev` is empty exactly at seq 1. The history of a fork gets no more.
    fn check_feed_shape(event: &Event) -> Result<(), Invalid> {
        let content = &event.content;
        if content.seq == 0 {
            return Err(Invalid::UnexpectedSeq {
                author: content.author,
                expected: 1,
                got: 0,
            });
        }
        if content.prev.is_none() != (content.seq == 1) {
            return Err(Invalid::PrevMismatch {
                author: content.author,
            });
        }
        Ok(())
    }

    /// What is known about a device without the history of a fork, so that unbound keys cannot
    /// fill the pending events: a bound device writes as its principal, and a new device starts
    /// with its binding.
    fn check_may_wait_for_history(&self, event: &Event) -> Result<(), Invalid> {
        let content = &event.content;
        if content.body.redeemed_invite().is_some() {
            return Ok(());
        }
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let principal = workforce
            .admitted_principal_of(&content.author)
            .ok_or(Invalid::UnknownDevice(content.author))?;
        if content.actor.principal() != principal {
            return Err(Invalid::ActorMismatch);
        }
        Ok(())
    }

    /// `prev` is empty exactly at seq 1, and otherwise an event of the same author with the
    /// previous seq. Nothing else about the feed is checked: equivocated feeds are admitted.
    fn check_feed(&self, event: &Event) -> Result<(), Invalid> {
        Self::check_feed_shape(event)?;
        let content = &event.content;
        let author = content.author;
        let prev_is_valid = match content.prev {
            None => true,
            Some(prev) => self
                .index
                .known
                .get(&prev)
                .is_some_and(|known| known.author == author && known.seq + 1 == content.seq),
        };
        if prev_is_valid {
            Ok(())
        } else {
            Err(Invalid::PrevMismatch { author })
        }
    }

    fn check_hlc(&self, event: &Event) -> Result<(), Invalid> {
        let hlc = event.content.hlc;
        if !hlc.is_admissible() {
            return Err(Invalid::HlcAtMaximum);
        }
        let follows_all = event
            .causal_parents()
            .all(|parent| self.index.known[&parent].hlc < event.content.hlc);
        if follows_all {
            Ok(())
        } else {
            Err(Invalid::HlcNotAfterParents)
        }
    }

    fn check_author(&self, event: &Event) -> Result<(), Invalid> {
        let content = &event.content;
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let principal = (self.index)
            .principal_after(content.author, content.prev)
            .ok_or(Invalid::UnknownDevice(content.author))?;
        if content.actor.principal() != principal {
            return Err(Invalid::ActorMismatch);
        }
        if let Actor::Agent { agent, session } = &content.actor {
            if !workforce.admits_agent(agent) {
                return Err(Invalid::UnknownAgent);
            }
            match workforce.admitted_session(session) {
                Some(folded) if folded.is_of(agent) && folded.device() == content.author => {}
                Some(_) => return Err(Invalid::SessionMismatch(*session)),
                None => return Err(Invalid::UnknownSession(*session)),
            }
        }
        Ok(())
    }

    /// A `DeviceBound` follows the device invite it redeems and
    /// proves with the invite key that this very device is meant. The author is not bound yet, or
    /// was bound otherwise, so the usual author check does not apply.
    fn check_binding(&self, event: &Event) -> Result<(), Invalid> {
        let content = &event.content;
        let EventBody::DeviceBound(bound) = &content.body else {
            unreachable!("the caller matched on a binding")
        };
        let invite = self.check_redeems(event, bound.invite, &bound.proof)?;
        match invite.kind {
            InviteKind::Device => {}
            InviteKind::Member { .. } | InviteKind::Replacement { .. } => {
                return Err(Invalid::InviteOfAnotherKind(bound.invite));
            }
        }
        if content.actor != Actor::Principal(invite.principal) {
            return Err(Invalid::ActorMismatch);
        }
        Ok(())
    }

    /// A `MemberJoined` redeems a member invite as a `DeviceBound` redeems a device invite, and
    /// the new member, the actor, signs that they accept this invite for this device. They are
    /// not a member in the causal past of the event: one who is binds more devices with device
    /// invites. A join of the same key that the event does not follow is a join at the same time,
    /// which the fold makes one member.
    fn check_member_joined(&self, event: &Event, trust: Trust) -> Result<(), Invalid> {
        let content = &event.content;
        let EventBody::MemberJoined(joined) = &content.body else {
            unreachable!("the caller matched on a member joining")
        };
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let invite = self.check_redeems(event, joined.invite, &joined.proof)?;
        match invite.kind {
            InviteKind::Member { .. } | InviteKind::Replacement { .. } => {}
            InviteKind::Device => return Err(Invalid::InviteOfAnotherKind(joined.invite)),
        }
        let accepted = &joined.accepted;
        if content.actor != Actor::Principal(accepted.signer) {
            return Err(Invalid::ActorMismatch);
        }
        let expected = MemberAccepted {
            invite: joined.invite,
            device: content.author,
        };
        if accepted.statement != expected {
            return Err(Invalid::AcceptedForAnotherJoin);
        }
        if trust == Trust::Untrusted && accepted.verify(Some(workforce.id)).is_err() {
            return Err(Invalid::BadPrincipalSignature);
        }
        if self.is_member_before(event, accepted.signer) {
            return Err(Invalid::AlreadyAMember(accepted.signer));
        }
        Ok(())
    }

    /// What a `DeviceBound` and a `MemberJoined` share: they follow the invite they redeem, with a
    /// proof by the invite key that this very device is meant.
    fn check_redeems(
        &self,
        event: &Event,
        invite: EventId,
        proof: &iroh_base::Signature,
    ) -> Result<&Invite, Invalid> {
        let content = &event.content;
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        if !content.deps.contains(&invite) {
            return Err(Invalid::InviteNotInParents);
        }
        let known = workforce
            .admitted_invite(&invite)
            .ok_or(Invalid::UnknownInvite(invite))?;
        known
            .key
            .verify_proof(workforce.id, invite, content.author, proof)
            .map_err(|_| Invalid::BadInviteProof)?;
        Ok(known)
    }

    /// Whether `principal` is a member in the causal past of `event`: seeded by the genesis, or
    /// joined by an event that `event` follows. Membership only grows, so this does not depend on
    /// what else has arrived.
    fn is_member_before(&self, event: &Event, principal: PrincipalKey) -> bool {
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let principal = workforce.key_here(&principal);
        let seeded = (workforce.members.get(&principal))
            .is_some_and(|member| member.joined == Joined::Genesis);
        seeded
            || workforce
                .admitted_joins(&principal)
                .any(|join| self.in_causal_past(event, join))
    }

    fn check_body(&self, event: &Event, trust: Trust) -> Result<(), Invalid> {
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let known_task = |task: &TaskId| {
            if workforce.admits_task(task) {
                Ok(())
            } else {
                Err(Invalid::UnknownTask(*task))
            }
        };
        let known_bundle = |bundle: &BundleId| {
            if workforce.admits_bundle(bundle) {
                Ok(())
            } else {
                Err(Invalid::UnknownBundle(*bundle))
            }
        };
        // Whether the bundle is folded here must not decide: only what the author had seen does.
        let seen_bundle = |bundle: &BundleId| {
            if self.in_causal_past(event, EventId::from(*bundle)) {
                known_bundle(bundle)
            } else {
                Err(Invalid::BundleOutsideCausalPast(*bundle))
            }
        };
        let is_bundle =
            |item: &ItemId| workforce.admits_bundle(&BundleId::from_bytes(*item.as_bytes()));
        let known_item = |item: &ItemId| {
            let as_task = TaskId::from_bytes(*item.as_bytes());
            if workforce.admits_task(&as_task) || is_bundle(item) {
                Ok(())
            } else {
                Err(Invalid::UnknownItem(*item))
            }
        };
        match &event.content.body {
            EventBody::Genesis(_) => Err(Invalid::DuplicateGenesis),
            EventBody::PolicySet(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Owner)?;
                if signed.statement.hlc != event.content.hlc {
                    return Err(Invalid::SignedForAnotherEvent("policy"));
                }
                // A policy this version cannot read is still admitted: a newer version may have
                // written it. The workforce keeps running on the last policy it could read.
                Ok(())
            }
            EventBody::WorkforceRenamed(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Owner)?;
                if signed.statement.hlc != event.content.hlc {
                    return Err(Invalid::SignedForAnotherEvent("rename"));
                }
                if signed.statement.name.trim().is_empty() {
                    return Err(Invalid::EmptyWorkforceName);
                }
                Ok(())
            }
            EventBody::InviteCreated(signed) => {
                let role = match signed.statement.kind {
                    InviteKind::Device => Role::Member,
                    InviteKind::Member { .. } | InviteKind::Replacement { .. } => Role::Owner,
                };
                self.check_signed_by_actor(signed, event, trust, role)?;
                match signed.statement.kind {
                    InviteKind::Replacement { principal }
                        if !self.was_removed_before(event, principal) =>
                    {
                        Err(Invalid::ReplacesKeyInUse(principal))
                    }
                    InviteKind::Device
                    | InviteKind::Member { .. }
                    | InviteKind::Replacement { .. } => Ok(()),
                }
            }
            EventBody::ForkAnnounced(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Owner)
            }
            EventBody::DeviceRemoved(signed) => self.check_removal(signed, event, trust),
            EventBody::OwnerAdded(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Founder)?;
                let OwnerAdded { principal, hlc } = signed.statement;
                if hlc != event.content.hlc {
                    return Err(Invalid::SignedForAnotherEvent("addition of an owner"));
                }
                if principal == workforce.founder {
                    return Err(Invalid::ChangesRoleOfFounder);
                }
                // By their own key here, not by one of the workforce this was forked from.
                if workforce.key_here(&principal) != principal
                    || !self.is_member_before(event, principal)
                {
                    return Err(Invalid::NotAMember(principal));
                }
                Ok(())
            }
            EventBody::OwnerRemoved(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Founder)?;
                let OwnerRemoved {
                    principal,
                    hlc,
                    written_by,
                } = signed.statement;
                if hlc != event.content.hlc {
                    return Err(Invalid::SignedForAnotherEvent("removal of an owner"));
                }
                if written_by != event.content.author {
                    return Err(Invalid::SignedForAnotherDevice);
                }
                if principal == workforce.founder {
                    return Err(Invalid::ChangesRoleOfFounder);
                }
                if !self.was_owner_before(event, principal) {
                    return Err(Invalid::NotOwner(principal));
                }
                Ok(())
            }
            EventBody::MemberRemoved(signed) => {
                self.check_signed_by_actor(signed, event, trust, Role::Owner)?;
                let MemberRemoved {
                    principal,
                    written_by,
                } = signed.statement;
                if written_by != event.content.author {
                    return Err(Invalid::SignedForAnotherDevice);
                }
                if principal == workforce.founder {
                    return Err(Invalid::RemovesFounder);
                }
                if principal == signed.signer {
                    return Err(Invalid::RemovesThemselves);
                }
                // By their own key here. The removal of an owner by another is admitted and void,
                // as that of a device of theirs.
                if workforce.key_here(&principal) != principal
                    || !self.is_member_before(event, principal)
                {
                    return Err(Invalid::NotAMember(principal));
                }
                Ok(())
            }
            EventBody::AgentDefined(AgentDefined { .. })
            | EventBody::AgentRemoved(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::Unknown { .. } => Ok(()),
            EventBody::BundleCreated(_) => Ok(()),
            EventBody::TaskCreated(TaskCreated {
                bundle, depends_on, ..
            }) => {
                bundle.iter().try_for_each(seen_bundle)?;
                depends_on.iter().try_for_each(|target| {
                    if self.in_causal_past(event, EventId::from(*target)) {
                        known_task(target)
                    } else {
                        Err(Invalid::TaskOutsideCausalPast(*target))
                    }
                })
            }
            EventBody::BundleEdited(edited) => known_bundle(&edited.bundle),
            EventBody::BundleMoved(moved) => {
                known_bundle(&moved.bundle)?;
                match event.content.actor {
                    Actor::Principal(_) => Ok(()),
                    Actor::Agent { .. } | Actor::Daemon(_) => {
                        Err(Invalid::BundleMovedNotByPrincipal)
                    }
                }
            }
            EventBody::SessionStarted(started) => {
                let agent = AgentId {
                    principal: workforce.key_here(&event.content.actor.principal()),
                    name: started.agent.clone(),
                };
                if !workforce.admits_agent(&agent) {
                    return Err(Invalid::UnknownAgent);
                }
                known_task(&started.task)
            }
            EventBody::SessionEnded(ended) => {
                let session = workforce
                    .admitted_session(&ended.session)
                    .ok_or(Invalid::UnknownSession(ended.session))?;
                let elsewhere = session.device() != event.content.author;
                // A takeover after the lease of the session's device ran out (section 9).
                let takes_over = matches!(event.content.actor, Actor::Daemon(_))
                    && ended.reason == EndReason::LeaseExpired
                    && session.started_as == workforce.key_here(&event.content.actor.principal());
                if ended.reason == EndReason::DeviceRemoved {
                    Err(Invalid::EndedByNoRemoval(ended.session))
                } else if elsewhere && !takes_over {
                    Err(Invalid::EndsSessionOfAnotherDevice(ended.session))
                } else if ended.head.is_some() && (session.role() != SessionRole::Work || elsewhere)
                {
                    Err(Invalid::HeadNotOfItsWorkSession)
                } else {
                    Ok(())
                }
            }
            EventBody::SessionUsage(crate::event::SessionUsage { session, .. })
            | EventBody::SessionTime(crate::event::SessionTime { session, .. }) => {
                let folded = workforce
                    .admitted_session(session)
                    .ok_or(Invalid::UnknownSession(*session))?;
                // A device that joined again as another principal still counts its own.
                if folded.started_as == event.content.actor.principal()
                    || folded.device() == event.content.author
                {
                    Ok(())
                } else {
                    Err(Invalid::SessionOfAnotherPrincipal(*session))
                }
            }
            EventBody::Reviewed(crate::event::Reviewed { task: item, .. })
            | EventBody::Merged(crate::event::Merged { task: item, .. })
            | EventBody::MergeClaimed(crate::event::MergeClaimed { task: item, .. }) => {
                known_task(item)
            }
            EventBody::CheckRun(run) => {
                known_task(&run.task)?;
                match run.stage {
                    CheckStage::Submission { session } => {
                        let submitted = workforce
                            .admitted_session(&session)
                            .ok_or(Invalid::UnknownSession(session))?;
                        if submitted.task() == run.task {
                            Ok(())
                        } else {
                            Err(Invalid::SessionOfAnotherItem(session))
                        }
                    }
                    CheckStage::Merge => Ok(()),
                }
            }
            EventBody::TargetMoved(_) => Ok(()),
            EventBody::TaskEdited(TaskEdited { task, changes }) => {
                known_task(task)?;
                changes.iter().try_for_each(|change| match change {
                    Change::Bundle(Some(bundle)) => seen_bundle(bundle),
                    Change::Title(_)
                    | Change::Body(_)
                    | Change::Priority(_)
                    | Change::Labels(_)
                    | Change::Requires(_)
                    | Change::ReviewLevel(_)
                    | Change::StepDone { .. }
                    | Change::RecoveryLevel(_)
                    | Change::Target(_)
                    | Change::Bundle(None) => Ok(()),
                })
            }
            EventBody::TaskMoved(TaskMoved { task, .. }) => known_task(task),
            EventBody::ItemArchived(crate::event::ItemRef { item })
            | EventBody::ItemUnarchived(crate::event::ItemRef { item }) => known_item(item),
            EventBody::Commented(comment) => {
                known_item(&comment.item)?;
                let plain = comment.kind == CommentKind::Plain
                    && comment.resolves.is_empty()
                    && comment.step.is_none()
                    && comment.lines.is_none()
                    && comment.head.is_none();
                if is_bundle(&comment.item) && !plain {
                    return Err(Invalid::BundleCommentNotPlain);
                }
                if comment.head.is_some() {
                    let of_its_work_session = match &event.content.actor {
                        Actor::Agent { session, .. } => {
                            workforce.admitted_session(session).is_some_and(|session| {
                                session.role() == SessionRole::Work
                                    && session.task() == comment.item
                                    && session.device() == event.content.author
                            })
                        }
                        Actor::Principal(_) | Actor::Daemon(_) => false,
                    };
                    if !of_its_work_session {
                        return Err(Invalid::HeadNotOfItsWorkSession);
                    }
                }
                // Whether the comment is already folded here must not decide whether it resolves:
                // only what the author had seen does.
                comment.resolves.iter().try_for_each(|resolved| {
                    if self.in_causal_past(event, EventId::from(*resolved)) {
                        Ok(())
                    } else {
                        Err(Invalid::CommentOutsideCausalPast(*resolved))
                    }
                })
            }
            EventBody::MentionsRead(read) => {
                known_item(&read.item)?;
                if self.in_causal_past(event, EventId::from(read.up_to)) {
                    Ok(())
                } else {
                    Err(Invalid::CommentOutsideCausalPast(read.up_to))
                }
            }
            EventBody::DraftRead(read) => {
                if !self.in_causal_past(event, EventId::from(read.item)) {
                    return Err(Invalid::ItemOutsideCausalPast(read.item));
                }
                known_item(&read.item)?;
                match event.content.actor {
                    Actor::Principal(_) => Ok(()),
                    Actor::Agent { .. } | Actor::Daemon(_) => Err(Invalid::DraftReadNotByPrincipal),
                }
            }
            EventBody::HoldPlaced(placed) => self.check_hold_scope(event, placed.scope),
            EventBody::HoldLifted(lifted) => {
                let scope = workforce
                    .admitted_hold(&lifted.hold)
                    .filter(|_| self.in_causal_past(event, lifted.hold))
                    .ok_or(Invalid::UnknownHold(lifted.hold))?;
                self.check_hold_scope(event, scope)
            }
            EventBody::TaskLinked(TaskLinked {
                task: item,
                depends_on,
            }) => {
                known_task(item)?;
                let target = match depends_on {
                    crate::crdt::SetChange::Add(target) => target,
                    crate::crdt::SetChange::Remove { value, .. } => value,
                };
                known_task(target)?;
                if target == item {
                    return Err(Invalid::SelfDependency);
                }
                Ok(())
            }
        }
    }

    /// Any member places and lifts a hold on the workforce; only its principal one on a device, by
    /// the bindings of the device in the causal past of the event.
    fn check_hold_scope(&self, event: &Event, scope: HoldScope) -> Result<(), Invalid> {
        match scope {
            HoldScope::Workforce => Ok(()),
            HoldScope::Device(device) => {
                let workforce = self.workforce.as_ref().expect("checked by the caller");
                let principals =
                    (self.index).principals_of(device, |join| self.in_causal_past(event, join));
                if principals.is_empty() {
                    return Err(Invalid::UnknownDevice(device));
                }
                if principals.contains(&workforce.key_here(&event.content.actor.principal())) {
                    Ok(())
                } else {
                    Err(Invalid::HoldOnAnotherPrincipalsDevice(device))
                }
            }
        }
    }

    /// Whether `event` follows a removal of `principal` as a member, void or not.
    fn was_removed_before(&self, event: &Event, principal: PrincipalKey) -> bool {
        self.index
            .removals_of_member(principal)
            .any(|removal| self.in_causal_past(event, removal))
    }

    /// Whether `principal` is the founder, or was made an owner by an event that `event` follows.
    /// Whether they still are is not asked: a removal of the role may be void, and what they wrote
    /// without it is void itself (SPEC §5, Owners).
    fn was_owner_before(&self, event: &Event, principal: PrincipalKey) -> bool {
        self.index.owners.founder == Some(principal)
            || (self.index.owners.additions_of(principal))
                .any(|addition| self.in_causal_past(event, addition))
    }

    /// A member removes their own devices, an owner those of any member, but not of the founder;
    /// never the device that writes the removal. Whose a device is follows from its bindings in the
    /// causal past of the event: another that arrives does not change it. The removal of a device
    /// of another owner is admitted and void: who is one is not for admission to say.
    fn check_removal(
        &self,
        signed: &Signed<DeviceRemoved>,
        event: &Event,
        trust: Trust,
    ) -> Result<(), Invalid> {
        self.check_signed_by_actor(signed, event, trust, Role::Member)?;
        let DeviceRemoved { device, written_by } = signed.statement;
        if written_by != event.content.author {
            return Err(Invalid::SignedForAnotherDevice);
        }
        if device == written_by {
            return Err(Invalid::RemovesItself);
        }
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        let principals =
            (self.index).principals_of(device, |join| self.in_causal_past(event, join));
        if principals.is_empty() {
            return Err(Invalid::UnknownDevice(device));
        }
        if principals.contains(&signed.signer) || signed.signer == workforce.founder {
            Ok(())
        } else if !self.was_owner_before(event, signed.signer) {
            Err(Invalid::RemovesDeviceOfAnotherMember(device))
        } else if principals.contains(&workforce.founder) {
            Err(Invalid::RemovesDeviceOfFounder(device))
        } else {
            Ok(())
        }
    }

    /// A statement for this workforce, signed by the actor of the event that carries it, whose role
    /// is `needed` or one that may do more. An owner may have lost the role since.
    fn check_signed_by_actor<T: Serialize>(
        &self,
        signed: &Signed<T>,
        event: &Event,
        trust: Trust,
        needed: Role,
    ) -> Result<(), Invalid> {
        let workforce = self.workforce.as_ref().expect("checked by the caller");
        if !workforce.admits_member(&signed.signer) {
            return Err(Invalid::NotAMember(signed.signer));
        }
        match needed {
            Role::Founder if signed.signer != workforce.founder => {
                return Err(Invalid::NotFounder(signed.signer));
            }
            Role::Owner if !self.was_owner_before(event, signed.signer) => {
                return Err(Invalid::NotOwner(signed.signer));
            }
            Role::Founder | Role::Owner | Role::Member => {}
        }
        if signed.signer != event.content.actor.principal() {
            return Err(Invalid::ActorMismatch);
        }
        if trust == Trust::Untrusted && signed.verify(Some(workforce.id)).is_err() {
            return Err(Invalid::BadPrincipalSignature);
        }
        Ok(())
    }

    /// Whether `target` is one of the causal parents of the event or one of their ancestors.
    fn in_causal_past(&self, event: &Event, target: EventId) -> bool {
        let Some(floor) = self.index.known.get(&target).map(|known| known.hlc) else {
            return false;
        };
        let mut seen = BTreeSet::new();
        let mut pending: Vec<EventId> = event.causal_parents().collect();
        while let Some(id) = pending.pop() {
            if id == target {
                return true;
            }
            // An ancestor has a smaller hlc than the events after it.
            if let Some(known) = self.index.known.get(&id)
                && known.hlc > floor
                && seen.insert(id)
            {
                pending.extend(known.parents.iter().copied());
            }
        }
        false
    }

    fn admit_genesis(&self, event: &Event, trust: Trust) -> Result<(), Invalid> {
        let content = &event.content;
        if content.workforce.is_some() {
            return Err(Invalid::GenesisNamesWorkforce);
        }
        let id = WorkforceId::from(event.id());
        if self.expected.is_some_and(|expected| expected != id) {
            return Err(Invalid::WrongWorkforce(id));
        }
        let EventBody::Genesis(signed) = &content.body else {
            unreachable!("the caller matched on a genesis body")
        };
        let genesis: &Genesis = &signed.statement;
        // The genesis of a fork continues the feed its device had in the parent workforce.
        let continues_a_feed = genesis.forked_from.is_some() && content.seq > 1;
        if content.seq == 0
            || content.prev.is_some() != (content.seq > 1)
            || (content.seq > 1 && !continues_a_feed)
            || !content.deps.is_empty()
        {
            return Err(Invalid::UnexpectedSeq {
                author: content.author,
                expected: 1,
                got: content.seq,
            });
        }
        if genesis.name.trim().is_empty() {
            return Err(GenesisError::EmptyName.into());
        }
        if genesis
            .forked_from
            .as_ref()
            .is_some_and(|fork| fork.heads.is_empty())
        {
            return Err(GenesisError::EmptyForkPoint.into());
        }
        if signed.signer != genesis.founder.principal {
            return Err(GenesisError::NotSignedByFounder.into());
        }
        if trust == Trust::Untrusted && signed.verify(None).is_err() {
            return Err(Invalid::BadPrincipalSignature);
        }
        if !genesis.founder.devices.contains(&content.author) {
            return Err(GenesisError::AuthorNotFounderDevice.into());
        }
        if content.actor != Actor::Principal(genesis.founder.principal) {
            return Err(GenesisError::ActorNotFounder.into());
        }
        let mut principals = std::collections::BTreeSet::new();
        let mut handles = std::collections::BTreeSet::new();
        let mut devices = std::collections::BTreeSet::new();
        for seed in std::iter::once(&genesis.founder).chain(&genesis.members) {
            if !principals.insert(seed.principal) {
                return Err(GenesisError::DuplicatePrincipal(seed.principal).into());
            }
            if !handles.insert(seed.handle.clone()) {
                return Err(GenesisError::DuplicateHandle(seed.handle.to_string()).into());
            }
            for device in &seed.devices {
                if !devices.insert(*device) {
                    return Err(GenesisError::DuplicateDevice(*device).into());
                }
            }
        }
        Ok(())
    }

    /// Checks what the acting agent may do, if the actor is one. Run by the author before signing,
    /// together with [`State::check_policy`]. These are guards against mistakes and shortcuts,
    /// not against members, who are trusted and whose keys are on disk. The daemon decides the
    /// actor from the connection, so for an agent in its sandbox they are the last word.
    pub fn check_actor(
        &self,
        author: DeviceKey,
        actor: &Actor,
        body: &EventBody,
    ) -> Result<(), PolicyViolation> {
        let Some(workforce) = &self.workforce else {
            return Ok(());
        };
        let joins_again =
            || (body.redeemed_invite()).is_some_and(|invite| self.lets_in(invite, author));
        if let Some(removal) = self.removal_of(author)
            && !joins_again()
        {
            return Err(PolicyViolation::AuthorRemoved {
                by: self.principal_label(&removal.by()),
            });
        }
        let Actor::Agent { session, .. } = actor else {
            return match body {
                EventBody::Reviewed(review) if review.verdict == Verdict::Escalate => {
                    Err(PolicyViolation::PrincipalCannotEscalate)
                }
                EventBody::Reviewed(review) if review.round_limit_reached.is_some() => {
                    Err(PolicyViolation::WrongRoundLimit(review.task))
                }
                // Only a principal's: a review session that runs beside one that requested
                // changes still gives its verdict, on a task that is open again.
                EventBody::Reviewed(review)
                    if matches!(actor, Actor::Principal(_))
                        && self.live_state(review.task) != Some(TaskState::Review) =>
                {
                    Err(PolicyViolation::NotInReview(review.task))
                }
                EventBody::TaskMoved(moved) if matches!(actor, Actor::Principal(_)) => {
                    if moved.to == TaskState::Review {
                        self.ensure_reviewable(moved.task)?;
                    }
                    self.check_open_while_held(moved)
                }
                EventBody::Genesis(_)
                | EventBody::PolicySet(_)
                | EventBody::WorkforceRenamed(_)
                | EventBody::AgentDefined(_)
                | EventBody::AgentRemoved(_)
                | EventBody::InviteCreated(_)
                | EventBody::DeviceBound(_)
                | EventBody::MemberJoined(_)
                | EventBody::DeviceProfile(_)
                | EventBody::ForkAnnounced(_)
                | EventBody::TaskCreated(_)
                | EventBody::TaskEdited(_)
                | EventBody::TaskMoved(_)
                | EventBody::TaskLinked(_)
                | EventBody::BundleCreated(_)
                | EventBody::BundleEdited(_)
                | EventBody::BundleMoved(_)
                | EventBody::ItemArchived(_)
                | EventBody::ItemUnarchived(_)
                | EventBody::Commented(_)
                | EventBody::SessionStarted(_)
                | EventBody::SessionEnded(_)
                | EventBody::Reviewed(_)
                | EventBody::Merged(_)
                | EventBody::TargetMoved(_)
                | EventBody::MergeClaimed(_)
                | EventBody::CheckRun(_)
                | EventBody::SessionUsage(_)
                | EventBody::SessionTime(_)
                | EventBody::MentionsRead(_)
                | EventBody::DraftRead(_)
                | EventBody::HoldPlaced(_)
                | EventBody::HoldLifted(_)
                | EventBody::DeviceRemoved(_)
                | EventBody::OwnerAdded(_)
                | EventBody::OwnerRemoved(_)
                | EventBody::MemberRemoved(_)
                | EventBody::Unknown { .. } => Ok(()),
            };
        };
        let folded = workforce
            .sessions
            .get(session)
            .ok_or(PolicyViolation::UnknownSession(*session))?;
        // A device that comes back to find its work session taken over names the session's last
        // head. Only its daemon does: what an agent comments never carries a head it chose. No
        // other end needs it: only a takeover ends a session on another device.
        let names_its_last_head = matches!(
            body,
            EventBody::Commented(comment)
                if comment.head.is_some()
                    && comment.item == folded.task()
                    && folded.role() == SessionRole::Work
        );
        let taken_over = folded
            .ended()
            .is_some_and(|ended| ended.reason == EndReason::LeaseExpired);
        if folded.device() == author && taken_over && names_its_last_head {
            return Ok(());
        }
        if !folded.is_live() || folded.device() != author {
            return Err(PolicyViolation::SessionNotLive(*session));
        }
        match body {
            EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::SessionStarted(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::CheckRun(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::BundleMoved(_) => Err(PolicyViolation::AgentCannotWrite(body.name())),
            EventBody::BundleCreated(created) => match created.state {
                BundleState::Draft => Ok(()),
                BundleState::Open | BundleState::Done | BundleState::Cancelled => {
                    Err(PolicyViolation::AgentOpensBundle)
                }
            },
            EventBody::SessionEnded(ended) if ended.session != *session => {
                Err(PolicyViolation::SessionEndsAnother)
            }
            EventBody::Reviewed(review) => {
                let reviewing = folded.task() == review.task
                    && matches!(folded.role(), SessionRole::Review { commit, .. } if commit == review.commit);
                let did_the_work = workforce.sessions.values().any(|other| {
                    other.agent() == folded.agent()
                        && other.task() == review.task
                        && other.role() == SessionRole::Work
                });
                if !reviewing || did_the_work {
                    return Err(PolicyViolation::NotTheReviewer);
                }
                if review.round_limit_reached
                    == self.round_limit_reached(review.task, review.verdict, actor)
                {
                    Ok(())
                } else {
                    Err(PolicyViolation::WrongRoundLimit(review.task))
                }
            }
            EventBody::TaskEdited(edited)
                if edited
                    .changes
                    .iter()
                    .any(|change| matches!(change, Change::RecoveryLevel(_))) =>
            {
                Err(PolicyViolation::AgentChangesRecovery(edited.task))
            }
            EventBody::TaskEdited(edited) => {
                let lowers = edited
                    .changes
                    .iter()
                    .any(|change| matches!(change, Change::ReviewLevel(_)))
                    && self.lowers_review(actor, edited);
                if lowers {
                    Err(PolicyViolation::AgentLowersReview(edited.task))
                } else {
                    Ok(())
                }
            }
            EventBody::TaskMoved(moved) => {
                if moved.to == TaskState::Done && moved.task == folded.task() {
                    Err(PolicyViolation::SessionFinishesItsTask)
                } else {
                    self.check_open_while_held(moved)
                }
            }
            EventBody::Commented(comment) => {
                let on_a_step_in_review =
                    comment.step.is_some() && matches!(folded.role(), SessionRole::Review { .. });
                if on_a_step_in_review {
                    Err(PolicyViolation::StepInReviewComment)
                } else {
                    Ok(())
                }
            }
            EventBody::TaskCreated(created) if created.recovery.is_some() => {
                Err(PolicyViolation::AgentSetsRecovery)
            }
            EventBody::TaskCreated(_)
            | EventBody::TaskLinked(_)
            | EventBody::BundleEdited(_)
            | EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::SessionEnded(_)
            | EventBody::Unknown { .. } => Ok(()),
        }
    }

    /// Refuses a member invite for a handle that a member has or had until they were removed, or
    /// another member invite that is
    /// open at `now_ms`: one nobody redeemed and that has not expired. Run by the author before
    /// signing, beside [`State::check_policy`], which knows no clock. A leaked invite can still
    /// give two members one handle; [`State::shares_handle`] flags them.
    pub fn check_member_invite(
        &self,
        body: &EventBody,
        now_ms: u64,
    ) -> Result<(), PolicyViolation> {
        let (EventBody::InviteCreated(signed), Some(workforce)) = (body, &self.workforce) else {
            return Ok(());
        };
        let (handle, replaced) = match &signed.statement.kind {
            InviteKind::Device => return Ok(()),
            InviteKind::Member { handle } => (handle, None),
            InviteKind::Replacement { principal } => {
                let member = (workforce.members.get(principal))
                    .ok_or(PolicyViolation::NotAMember(*principal))?;
                (&member.handle, Some(*principal))
            }
        };
        if let Some(principal) = replaced
            && self.removal_of_member(principal).is_none()
        {
            return Err(PolicyViolation::ReplacesKeyInUse(
                self.principal_label(&principal),
            ));
        }
        let of_a_member = self.members().any(|(_, member)| member.handle == *handle);
        // What they wrote and the old mentions of them would read as those of the new member.
        let of_a_former_member =
            (self.former_members()).any(|(_, member, _)| member.handle == *handle);
        let of_an_open_invite = (workforce.invites.iter()).any(|(id, invite)| {
            self.is_open(invite, now_ms) && workforce.handle_by(id) == Some(handle)
        });
        if of_a_member || of_an_open_invite {
            Err(PolicyViolation::HandleTaken(handle.clone()))
        } else if of_a_former_member && replaced.is_none() {
            Err(PolicyViolation::HandleOfFormerMember(handle.clone()))
        } else {
            Ok(())
        }
    }

    /// Refuses opening an item a live work session holds, which would show it `open`, ready for
    /// the dispatcher, while the session works on it. Moving it to `draft`, `done` or `cancelled`
    /// is fine: the session stops after its current turn. Only the daemon opens a held item, that
    /// of a session that ends, before it writes the end.
    fn check_open_while_held(&self, moved: &TaskMoved) -> Result<(), PolicyViolation> {
        match self.holder(moved.task, &SessionRole::Work) {
            Some(holder) if moved.to == TaskState::Open => Err(PolicyViolation::OpenWhileHeld {
                item: moved.task,
                session: holder.id(),
            }),
            Some(_) | None => Ok(()),
        }
    }

    /// Whether an edit by an agent lowers the review level of an item the agent has worked on.
    /// Supervisors, agents with the `supervise` role, may lower it.
    fn lowers_review(&self, actor: &Actor, edited: &TaskEdited) -> bool {
        let (Some(workforce), Actor::Agent { agent, .. }) = (&self.workforce, actor) else {
            return false;
        };
        let supervises = workforce
            .agents
            .get(agent)
            .and_then(|definition| definition.value().as_ref())
            .is_some_and(|definition| definition.roles.contains(AgentRole::Supervise));
        let worked_on = workforce
            .sessions
            .values()
            .any(|session| session.agent() == agent && session.task() == edited.task);
        let Some(item) = workforce.tasks.get(&edited.task) else {
            return false;
        };
        if supervises || !worked_on {
            return false;
        }
        let policy = &workforce.policy.value().policy;
        // A level the policy no longer has ranks below every level.
        let rank = |level: &ReviewLevelName| policy.review_rank(level).map(|rank| rank + 1);
        let before = rank(item.effective_review_level(policy));
        edited
            .changes
            .iter()
            .filter_map(|change| {
                let Change::ReviewLevel(review) = change else {
                    return None;
                };
                Some(review.as_ref().unwrap_or(&policy.tasks.review))
            })
            .any(|after| rank(after).unwrap_or(0) < before.unwrap_or(0))
    }

    /// Checks an edit after which the target of each task is what `target_after` says. A task that
    /// work has begun on keeps its target: its commits are on top of that branch. And a task whose
    /// target changes leaves no dependency between two targets, whichever end of it it is.
    fn check_targets_after<'a>(
        &'a self,
        workforce: &'a Workforce,
        target_after: impl Fn(&'a Task) -> &'a BranchName,
    ) -> Result<(), PolicyViolation> {
        let changes = |task: &'a Task| target_after(task) != workforce.target_of_task(task);
        for task in workforce.tasks.values().filter(|task| changes(task)) {
            let begun = self.work_head(task.id()).is_some()
                || self.holder(task.id(), &SessionRole::Work).is_some();
            if begun {
                return Err(PolicyViolation::TargetOfBegunWork {
                    task: task.id(),
                    from: workforce.target_of_task(task).clone(),
                    to: target_after(task).clone(),
                });
            }
        }
        for dependent in workforce.tasks.values() {
            for dependency in dependent
                .depends_on()
                .values()
                .filter_map(|id| workforce.tasks.get(id))
            {
                if changes(dependent) || changes(dependency) {
                    same_target(dependent, dependency, &target_after)?;
                }
            }
        }
        Ok(())
    }

    /// Whether `principal` may do what an owner does.
    pub fn is_owner(&self, principal: &PrincipalKey) -> bool {
        self.role_of(principal)
            .is_some_and(|role| role.includes(Role::Owner))
    }

    /// Refuses to make `principal` an owner, or to take the role back, before it is signed.
    fn check_owner_change(
        &self,
        signer: &PrincipalKey,
        principal: PrincipalKey,
    ) -> Result<Role, PolicyViolation> {
        if self.role_of(signer) != Some(Role::Founder) {
            return Err(PolicyViolation::FounderOnly);
        }
        match self.role_of(&principal) {
            None => Err(PolicyViolation::NotAMember(principal)),
            Some(Role::Founder) => Err(PolicyViolation::ChangesRoleOfFounder),
            Some(role @ (Role::Owner | Role::Member)) => Ok(role),
        }
    }

    /// What is asked of a removal before it is signed: what admission asks, that it would count, and
    /// that the device is not removed yet, as a second removal would only void more of what it
    /// wrote.
    fn check_may_remove(&self, signed: &Signed<DeviceRemoved>) -> Result<(), PolicyViolation> {
        let DeviceRemoved { device, written_by } = signed.statement;
        if device == written_by {
            return Err(PolicyViolation::RemovesItself);
        }
        let principal = self
            .principal_of(&device)
            .ok_or(PolicyViolation::UnknownDevice(device))?;
        if principal != signed.signer {
            if !self.is_owner(&signed.signer) {
                return Err(PolicyViolation::RemovesDeviceOfAnotherMember(device));
            }
            let by_founder = self.role_of(&signed.signer) == Some(Role::Founder);
            if self.is_owner(&principal) && !by_founder {
                return Err(PolicyViolation::RemovesDeviceOfOwner(device));
            }
        }
        match self.removal_of(device) {
            Some(_) => Err(PolicyViolation::AlreadyRemoved(device)),
            None => Ok(()),
        }
    }

    /// What is asked of the removal of a member before it is signed, as
    /// [`State::check_may_remove`] asks it for a device. That the signer is an owner is checked
    /// for every statement of one.
    fn check_may_remove_member(
        &self,
        signed: &Signed<MemberRemoved>,
    ) -> Result<(), PolicyViolation> {
        let principal = signed.statement.principal;
        if self.removal_of_member(principal).is_some() {
            return Err(PolicyViolation::MemberAlreadyRemoved(
                self.principal_label(&principal),
            ));
        }
        match self.role_of(&principal) {
            None => Err(PolicyViolation::NotAMember(principal)),
            Some(Role::Founder) => Err(PolicyViolation::RemovesFounder),
            Some(Role::Owner | Role::Member) if principal == signed.signer => {
                Err(PolicyViolation::RemovesThemselves)
            }
            Some(Role::Owner) if self.role_of(&signed.signer) != Some(Role::Founder) => Err(
                PolicyViolation::RemovesOwner(self.principal_label(&principal)),
            ),
            Some(Role::Owner | Role::Member) => Ok(()),
        }
    }

    /// Checks the rules that depend on the current policy and item states. Run by the author
    /// before signing; see the module documentation for why peers do not repeat it.
    pub fn check_policy(&self, body: &EventBody) -> Result<(), PolicyViolation> {
        let Some(workforce) = &self.workforce else {
            return Ok(());
        };
        if let Some(statement) = body.signed_as_owner()
            && !self.is_owner(&statement.signer)
        {
            return Err(PolicyViolation::OwnersOnly(statement.does));
        }
        let policy = &workforce.policy.value().policy;
        let item_of = |id: &TaskId| {
            workforce
                .tasks
                .get(id)
                .ok_or(PolicyViolation::UnknownTask(*id))
        };
        let known_item = |id: &ItemId| self.item(*id).ok_or(PolicyViolation::UnknownItem(*id));
        let bundle_of = |id: &BundleId| {
            workforce
                .bundles
                .get(id)
                .ok_or(PolicyViolation::UnknownBundle(*id))
        };
        let joinable_bundle = |id: &BundleId| match bundle_of(id)?.item().archived_at() {
            Some(_) => Err(PolicyViolation::BundleArchived(*id)),
            None => Ok(()),
        };
        let known_review = |review: &Option<ReviewLevelName>| match review {
            Some(level) if policy.review_level(level).is_none() => {
                Err(PolicyViolation::UnknownReviewLevel {
                    name: level.clone(),
                    valid: OneOf::new(policy.review.iter().map(|level| &level.name)),
                })
            }
            Some(_) | None => Ok(()),
        };
        let known_recovery = |recovery: &Option<RecoveryLevelName>| match recovery {
            Some(level) if policy.recovery_level(level).is_none() => {
                Err(PolicyViolation::UnknownRecoveryLevel {
                    name: level.clone(),
                    valid: OneOf::new(policy.recovery.iter().map(|level| &level.name)),
                })
            }
            Some(_) | None => Ok(()),
        };
        let because_on = |item: &crate::item::Item, because: Option<CommentId>| match because {
            Some(comment) if !item.comments().contains_key(&comment) => {
                Err(PolicyViolation::UnknownComment(comment))
            }
            Some(_) | None => Ok(()),
        };

        match body {
            EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::Unknown { .. } => Ok(()),
            EventBody::DeviceRemoved(signed) => self.check_may_remove(signed),
            EventBody::MemberRemoved(signed) => self.check_may_remove_member(signed),
            EventBody::OwnerAdded(signed) => {
                let principal = signed.statement.principal;
                match self.check_owner_change(&signed.signer, principal)? {
                    Role::Member => Ok(()),
                    Role::Founder | Role::Owner => Err(PolicyViolation::AlreadyOwner(principal)),
                }
            }
            EventBody::OwnerRemoved(signed) => {
                let principal = signed.statement.principal;
                match self.check_owner_change(&signed.signer, principal)? {
                    Role::Owner => Ok(()),
                    Role::Founder | Role::Member => Err(PolicyViolation::NotAnOwner(principal)),
                }
            }
            EventBody::Commented(comment) => {
                if comment.text.trim().is_empty() && comment.resolves.is_empty() {
                    return Err(PolicyViolation::EmptyComment);
                }
                if let Some(lines) = &comment.lines
                    && (lines.first == 0 || lines.first > lines.last)
                {
                    return Err(PolicyViolation::NoLines {
                        first: lines.first,
                        last: lines.last,
                    });
                }
                let item = known_item(&comment.item)?;
                for resolved in &comment.resolves {
                    let target = item
                        .comments()
                        .get(resolved)
                        .filter(|target| target.kind.is_resolvable())
                        .ok_or(PolicyViolation::NotResolvable(*resolved))?;
                    if target.resolved().is_some() {
                        return Err(PolicyViolation::AlreadyResolved(*resolved));
                    }
                }
                // A bundle has no steps; admission refuses a step on one.
                let task = self
                    .task_id(comment.item)
                    .and_then(|task| workforce.tasks.get(&task));
                match (comment.step, task) {
                    (Some(step), Some(task)) if task.step(step).is_none() => {
                        Err(PolicyViolation::UnknownStep(step))
                    }
                    (Some(_) | None, _) => Ok(()),
                }
            }
            EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::SessionStarted(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::CheckRun(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_) => Ok(()),
            EventBody::MentionsRead(read) => because_on(known_item(&read.item)?, Some(read.up_to)),
            EventBody::DraftRead(read) => known_item(&read.item).map(|_| ()),
            EventBody::SessionEnded(ended) => {
                let submitted = matches!(ended.reason, crate::session::EndReason::Submitted);
                let item = workforce
                    .sessions
                    .get(&ended.session)
                    .map(|session| session.task());
                match item.and_then(|item| workforce.tasks.get(&item)) {
                    Some(item) if submitted && has_open(item, CommentKind::ChangeRequest) => {
                        Err(PolicyViolation::OpenChangeRequests(item.id()))
                    }
                    Some(_) | None => Ok(()),
                }
            }
            EventBody::Reviewed(review) => {
                let item = item_of(&review.task)?;
                because_on(item.item(), review.because)?;
                match self.submission(review.task) {
                    Some((commit, _)) if commit == review.commit => {}
                    Some(_) | None => return Err(PolicyViolation::StaleReview(review.task)),
                }
                let changes_open = has_open(item, CommentKind::ChangeRequest);
                match review.verdict {
                    // After a step requested changes, the others still review the same commit:
                    // their approvals are recorded and count for nothing. At the round limit, the
                    // principal's approval decides over the open change requests.
                    Verdict::Approve
                        if changes_open
                            && !matches!(
                                self.review_status(review.task),
                                Some(
                                    ReviewStatus::ChangesRequested
                                        | ReviewStatus::RoundLimitReached { .. }
                                )
                            ) =>
                    {
                        Err(PolicyViolation::OpenChangeRequests(review.task))
                    }
                    Verdict::RequestChanges if !changes_open => {
                        Err(PolicyViolation::NoChangeRequests(review.task))
                    }
                    Verdict::Approve | Verdict::RequestChanges | Verdict::Escalate => Ok(()),
                }
            }
            EventBody::AgentDefined(_) | EventBody::AgentRemoved(_) => Ok(()),
            EventBody::TaskCreated(created) => {
                if created.title.trim().is_empty() {
                    return Err(PolicyViolation::EmptyTitle);
                }
                match created.state {
                    TaskState::Open | TaskState::Draft => {}
                    state @ (TaskState::Active
                    | TaskState::Review
                    | TaskState::Done
                    | TaskState::Cancelled) => {
                        return Err(PolicyViolation::CreatedInState(state));
                    }
                }
                if created.priority.is_none() {
                    return Err(PolicyViolation::PriorityRequired);
                }
                Body::parse(&created.body)?;
                known_review(&created.review)?;
                known_recovery(&created.recovery)?;
                created.bundle.iter().try_for_each(joinable_bundle)?;
                // No cycle to look for: nothing depends on a task that does not exist yet.
                let target = workforce.target_of(created.target.as_ref(), created.bundle);
                created.depends_on.iter().try_for_each(|dependency| {
                    let of_dependency = workforce.target_of_task(item_of(dependency)?);
                    if of_dependency == target {
                        Ok(())
                    } else {
                        Err(PolicyViolation::NewDependencyAcrossTargets {
                            target: target.clone(),
                            dependency: *dependency,
                            dependency_target: of_dependency.clone(),
                        })
                    }
                })
            }
            EventBody::TaskEdited(edited) => {
                let item = item_of(&edited.task)?;
                let (mut own_target, mut bundle) = (item.own_target(), item.bundle());
                for change in &edited.changes {
                    match change {
                        Change::Title(title) => {
                            if title.trim().is_empty() {
                                return Err(PolicyViolation::EmptyTitle);
                            }
                        }
                        Change::Body(text) => {
                            Body::parse(text)?;
                        }
                        Change::StepDone { step, .. } => {
                            if item.step(*step).is_none() {
                                return Err(PolicyViolation::UnknownStep(*step));
                            }
                        }
                        Change::Priority(None) => return Err(PolicyViolation::PriorityRequired),
                        Change::Priority(Some(_)) | Change::Labels(_) | Change::Requires(_) => {}
                        Change::Target(target) => own_target = target.as_ref(),
                        Change::ReviewLevel(review) => known_review(review)?,
                        Change::RecoveryLevel(recovery) => known_recovery(recovery)?,
                        Change::Bundle(joined) => {
                            joined.iter().try_for_each(joinable_bundle)?;
                            bundle = *joined;
                        }
                    }
                }
                self.check_targets_after(workforce, |task| {
                    if task.id() == edited.task {
                        workforce.target_of(own_target, bundle)
                    } else {
                        workforce.target_of_task(task)
                    }
                })
            }
            EventBody::TaskMoved(moved) => because_on(item_of(&moved.task)?.item(), moved.because),
            EventBody::BundleCreated(created) => {
                if created.title.trim().is_empty() {
                    return Err(PolicyViolation::EmptyTitle);
                }
                match created.state {
                    BundleState::Draft | BundleState::Open => Ok(()),
                    state @ (BundleState::Done | BundleState::Cancelled) => {
                        Err(PolicyViolation::BundleCreatedInState(state))
                    }
                }
            }
            EventBody::BundleEdited(edited) => {
                let mut bundle_target = bundle_of(&edited.bundle)?.target();
                for change in &edited.changes {
                    match change {
                        BundleChange::Title(title) if title.trim().is_empty() => {
                            return Err(PolicyViolation::EmptyTitle);
                        }
                        BundleChange::Title(_)
                        | BundleChange::Body(_)
                        | BundleChange::Priority(_) => {}
                        BundleChange::Target(target) => bundle_target = target.as_ref(),
                    }
                }
                self.check_targets_after(workforce, |task| {
                    if task.bundle() == Some(edited.bundle) {
                        workforce.target_of(task.own_target().or(bundle_target), None)
                    } else {
                        workforce.target_of_task(task)
                    }
                })
            }
            EventBody::BundleMoved(moved) => {
                because_on(bundle_of(&moved.bundle)?.item(), moved.because)
            }
            EventBody::TaskLinked(linked) => {
                let dependent = item_of(&linked.task)?;
                let target = match &linked.depends_on {
                    crate::crdt::SetChange::Add(target)
                    | crate::crdt::SetChange::Remove { value: target, .. } => target,
                };
                if *target == linked.task {
                    return Err(PolicyViolation::LinkToSelf(linked.task));
                }
                match &linked.depends_on {
                    crate::crdt::SetChange::Remove { .. } => Ok(()),
                    crate::crdt::SetChange::Add(target) => {
                        let dependency = item_of(target)?;
                        if self.dependency_graph().reaches(*target, linked.task) {
                            return Err(PolicyViolation::DependencyCycle {
                                from: linked.task,
                                to: *target,
                            });
                        }
                        same_target(dependent, dependency, |task| workforce.target_of_task(task))
                    }
                }
            }
            EventBody::ItemArchived(reference) => {
                let item = self
                    .item(reference.item)
                    .ok_or(PolicyViolation::UnknownItem(reference.item))?;
                if item.archived_at().is_some() {
                    return Err(PolicyViolation::AlreadyArchived(reference.item));
                }
                match (self.task_id(reference.item), self.bundle_id(reference.item)) {
                    (Some(task), _) => {
                        let state = item_of(&task)?.state();
                        if state.is_terminal() {
                            Ok(())
                        } else {
                            Err(PolicyViolation::ArchiveRequiresTerminal { state })
                        }
                    }
                    (None, Some(bundle)) => {
                        let state = bundle_of(&bundle)?.state();
                        if state.is_terminal() {
                            Ok(())
                        } else {
                            Err(PolicyViolation::BundleArchiveRequiresTerminal { state })
                        }
                    }
                    (None, None) => Err(PolicyViolation::UnknownItem(reference.item)),
                }
            }
            EventBody::ItemUnarchived(reference) => {
                if self
                    .item(reference.item)
                    .ok_or(PolicyViolation::UnknownItem(reference.item))?
                    .archived_at()
                    .is_some()
                {
                    Ok(())
                } else {
                    Err(PolicyViolation::NotArchived(reference.item))
                }
            }
        }
    }
}
