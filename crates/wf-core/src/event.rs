//! The signed event envelope and the M0 event bodies.

use std::collections::{BTreeMap, BTreeSet};

use iroh_base::Signature;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::autonomy::Autonomy;
use crate::body::StepId;
use crate::crdt::SetChange;
use crate::encoding::{self, EncodingError};
use crate::hlc::Hlc;
use crate::hold::HoldScope;
use crate::id::{BundleId, CommentId, EventId, ItemId, SessionId, TaskId, WorkforceId};
use crate::identity::{
    Actor, DeviceKey, DeviceSigner, InviteKey, KeyError, MemberSeed, PrincipalKey, Signed,
};
use crate::item::{BundleState, Priority, TaskState};
use crate::name::{
    AgentName, CommandName, Handle, HarnessName, Label, NameError, RecoveryLevelName, Requirement,
    ReviewLevelName,
};
use crate::policy::BranchName;
use crate::session::{AgentRoles, CommitId, EndReason, SessionRole, Verdict};
use crate::usage::{ToolTime, Usage};

pub const EVENT_VERSION: u16 = 7;

/// Longer events are refused at admission, so every event fits a sync frame with room to spare.
pub const MAX_EVENT_LEN: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error(transparent)]
    Encoding(#[from] EncodingError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("signer is not the author of this event")]
    SignerMismatch,
}

/// A frozen point in a parent workforce's history. `None` in genesis unless the workforce is a fork.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkPoint {
    pub workforce: WorkforceId,
    pub heads: Vec<EventId>,
}

/// Creates a workforce. The founder holds `owner`; seeded members hold `member`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Genesis {
    pub name: String,
    pub founder: MemberSeed,
    pub members: Vec<MemberSeed>,
    /// Policy TOML, stored verbatim.
    pub policy: String,
    pub forked_from: Option<ForkPoint>,
}

/// Replaces the policy. Signed by an owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySet {
    /// Policy TOML, stored verbatim.
    pub policy: String,
    /// The `hlc` of the event that carries the policy. The signature covers only the workforce
    /// and this statement, so without it any member's device could write an old signed policy
    /// into a new event and let it win by its newer stamp.
    pub hlc: Hlc,
}

/// Renames the workforce. Signed by an owner. The id, and everything in the workforce, stays.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkforceRenamed {
    pub name: String,
    /// The `hlc` of the event that carries the name, for the reason [`PolicySet::hlc`] gives: so
    /// that an old signed rename cannot win again in a newer event.
    pub hlc: Hlc,
}

/// Defines or redefines an agent of the acting principal. The name is the identity.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDefined {
    pub name: AgentName,
    pub harness: HarnessName,
    pub model: Option<String>,
    pub capabilities: Vec<Requirement>,
    /// The kinds of session the dispatcher starts it for.
    pub roles: AgentRoles,
    pub autonomy: Autonomy,
    /// What the agent is told in every brief, before the item: how its owner wants it to work.
    pub instructions: Option<String>,
}

/// Removes an agent of the acting principal. Its sessions and what they wrote stay; defining it
/// again brings it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRemoved {
    pub name: AgentName,
}

/// What redeeming an invite adds to the workforce.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InviteKind {
    /// Another device of the principal who signed the invite, by a `DeviceBound`.
    Device,
    /// A new member with this handle, a principal of their own, and their first device, by a
    /// `MemberJoined`. Signed by an owner.
    Member { handle: Handle },
    /// The member who had `principal`, a key that was removed, goes on with a new one: whoever joins
    /// with it, by a `MemberJoined`, takes over their handle and what waits on them. Signed by an
    /// owner.
    Replacement { principal: PrincipalKey },
}

/// Publishes the public half of an invite key. Signed by the principal the invite binds a device
/// to, or for a member invite by an owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteCreated {
    pub kind: InviteKind,
    pub invite: InviteKey,
    /// Milliseconds since the Unix epoch. Enforced by whoever serves the join, not at admission.
    pub expires_ms: u64,
}

/// Binds the author to the principal of the invite, for what it writes from here on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceBound {
    pub invite: EventId,
    /// By the invite key over the workforce, the invite event id and the author key.
    pub proof: Signature,
}

/// Makes the actor a new member, with the handle of the `Member` invite it redeems, and binds the
/// author to them, for what it writes from here on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberJoined {
    pub invite: EventId,
    /// By the invite key over the workforce, the invite event id and the author key, as for
    /// [`DeviceBound::proof`].
    pub proof: Signature,
    /// Signed by the new member's principal key, the actor of the event.
    pub accepted: Signed<MemberAccepted>,
}

/// What the new member signs when joining: that they accept this invite, for this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberAccepted {
    pub invite: EventId,
    pub device: DeviceKey,
}

/// What a device says about itself. Last writer wins per device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfile {
    pub name: String,
    /// What the device has, as requirements separated by commas or spaces, such as `gpu, os:linux`.
    /// Read it with [`DeviceProfile::hardware_requirements`].
    pub hardware: String,
    pub agents: BTreeMap<AgentName, u32>,
    pub max_sessions: u32,
}

impl DeviceProfile {
    /// Parses hardware as it is written for a profile.
    pub fn parse_hardware(text: &str) -> Result<BTreeSet<Requirement>, NameError> {
        hardware_words(text).map(Requirement::new).collect()
    }

    /// The requirements the hardware of the device meets. Words that are not requirements, as
    /// older versions wrote, are left out.
    pub fn hardware_requirements(&self) -> BTreeSet<Requirement> {
        hardware_words(&self.hardware)
            .filter_map(|word| Requirement::new(word).ok())
            .collect()
    }
}

fn hardware_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| character == ',' || character.is_whitespace())
        .filter(|word| !word.is_empty())
}

/// Written in a parent workforce by an owner who forked it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkAnnounced {
    pub to: WorkforceId,
    /// The members the fork keeps.
    pub members: Vec<PrincipalKey>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCreated {
    pub title: String,
    pub body: String,
    pub priority: Option<Priority>,
    pub labels: Vec<Label>,
    pub requires: Vec<Requirement>,
    /// The review level of the item; `None` for the policy's for tasks.
    pub review: Option<ReviewLevelName>,
    /// The recovery level of the item; `None` for the policy's for tasks.
    pub recovery: Option<RecoveryLevelName>,
    /// The bundle the task is in from the start. In an event of its own, it would leave a moment
    /// in which the task is in no bundle and something starts it.
    pub bundle: Option<BundleId>,
    /// The tasks it waits for from the start, for the same reason.
    pub depends_on: Vec<TaskId>,
    /// The branch its work goes into; `None` for its bundle's, else the policy's.
    pub target: Option<BranchName>,
    pub state: TaskState,
}

/// One edit to an item field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    Title(String),
    Body(String),
    Priority(Option<Priority>),
    Labels(SetChange<Label>),
    Requires(SetChange<Requirement>),
    ReviewLevel(Option<ReviewLevelName>),
    /// Ticks or unticks a step, named by the hash of its text. Ignored when the body has no
    /// such step.
    StepDone {
        step: StepId,
        done: bool,
    },
    /// The recovery level of the item; `None` goes back to the policy's for tasks.
    RecoveryLevel(Option<RecoveryLevelName>),
    /// The bundle the task is in, if any: a register, so a task is in one bundle at most.
    Bundle(Option<BundleId>),
    /// The branch the work of the task goes into; `None` goes back to its bundle's, else the
    /// policy's.
    Target(Option<BranchName>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEdited {
    pub task: TaskId,
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskMoved {
    pub task: TaskId,
    pub to: TaskState,
    /// The session whose start or end this move carries out, when the daemon makes it for one.
    pub by_session: Option<SessionId>,
    /// The comment on the item that says why, written just before.
    pub because: Option<CommentId>,
}

/// The one relation that changes behaviour. Informational relations are derived from text
/// instead.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLinked {
    pub task: TaskId,
    pub depends_on: SetChange<TaskId>,
}

/// Creates a bundle: tasks planned, run and followed as one (SPEC §8, Bundles).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleCreated {
    pub title: String,
    pub body: String,
    pub priority: Option<Priority>,
    /// The target of its tasks that name none of their own; `None` for the policy's.
    pub target: Option<BranchName>,
    /// `Draft` or `Open`.
    pub state: BundleState,
}

/// One edit to a bundle field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BundleChange {
    Title(String),
    Body(String),
    Priority(Option<Priority>),
    /// The target of its tasks that name none of their own; `None` goes back to the policy's.
    Target(Option<BranchName>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleEdited {
    pub bundle: BundleId,
    pub changes: Vec<BundleChange>,
}

/// A principal moved a bundle. Its members stay where they are; the bundle's state only gates
/// them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleMoved {
    pub bundle: BundleId,
    pub to: BundleState,
    /// The comment on the bundle that says why, written just before.
    pub because: Option<CommentId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemRef {
    pub item: ItemId,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commented {
    /// The task or bundle it is on.
    pub item: ItemId,
    pub text: String,
    pub kind: CommentKind,
    /// Blockers and change requests of the item that this comment resolves.
    pub resolves: Vec<CommentId>,
    /// The step of the item's body the comment is about, named by the hash of its text. The link
    /// is not checked when read, so it dangles once the step is edited.
    pub step: Option<StepId>,
    /// The lines of the diff of the item's work the comment is about.
    pub lines: Option<LineAnchor>,
    /// Where the branch of the work session that comments was, when it moved since the session
    /// named a head last. Set by the daemon after it imported the commit, never by the agent.
    pub head: Option<CommitId>,
}

impl Commented {
    pub fn plain(item: ItemId, text: impl Into<String>) -> Self {
        Self {
            item,
            text: text.into(),
            kind: CommentKind::Plain,
            resolves: Vec::new(),
            step: None,
            lines: None,
            head: None,
        }
    }

    /// The text as it reads away from the diff: where the lines it is about are, and the lines
    /// themselves, above it.
    pub fn text_with_lines(&self) -> String {
        match &self.lines {
            None => self.text.clone(),
            Some(lines) => {
                let quote: String = lines
                    .quote
                    .lines()
                    .map(|line| format!("    {line}\n"))
                    .collect();
                format!("{}:\n{quote}\n{}", lines.heading(), self.text)
            }
        }
    }
}

/// Lines of the diff of an item's work against its target, as a comment names them: they stay
/// where they were when the branch moves on, as of the commit they were read at.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LineAnchor {
    /// The commit whose diff the lines are of.
    pub commit: CommitId,
    /// The file, by its path after the change.
    pub path: String,
    /// Which side of the diff `first` and `last` count on.
    pub side: DiffSide,
    /// The first and the last line, from 1, the last no smaller than the first.
    pub first: u32,
    pub last: u32,
    /// The lines as the diff showed them, each after its `+`, `-` or space: for reading the
    /// comment without the diff, and after the lines changed.
    pub quote: String,
}

/// Which side of a diff a line number counts on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DiffSide {
    /// Before the change: for lines it removes, and only those.
    Old,
    /// After the change.
    New,
}

impl LineAnchor {
    /// `src/lib.rs:12-14`, `src/lib.rs:12`: where the lines are, as editors and compilers write
    /// it.
    pub fn location(&self) -> String {
        let lines = if self.first == self.last {
            self.first.to_string()
        } else {
            format!("{}-{}", self.first, self.last)
        };
        format!("{}:{lines}", self.path)
    }

    /// `src/lib.rs:12-14 at a8d49484`, saying which side lines removed are numbered on.
    pub fn heading(&self) -> String {
        let commit = self.commit.short();
        let side = match self.side {
            DiffSide::New => "",
            DiffSide::Old => ", removed, numbered as before the change,",
        };
        format!("{}{side} at {commit}", self.location())
    }
}

/// What a comment is for: most kinds hold something up until they are resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommentKind {
    Plain,
    /// The work cannot start or continue until it is resolved.
    Blocker,
    /// The work has to do this before it is submitted.
    ChangeRequest,
    /// A change request the daemon's check runner wrote because checks of the item's merge
    /// result failed, one per failed run. Counted by [`State::failed_check_runs`](crate::state::State), and otherwise
    /// a change request.
    CheckFailure,
    /// The message the agent gives as it submits, for a history that is not made from the task:
    /// of the one commit the work lands as when the policy squashes, and the text of a pull
    /// request that does not name its task. It holds up nothing.
    CommitMessage,
}

impl CommentKind {
    /// Whether the comment holds something up until another comment resolves it.
    pub fn is_resolvable(self) -> bool {
        match self {
            CommentKind::Blocker | CommentKind::ChangeRequest | CommentKind::CheckFailure => true,
            CommentKind::Plain | CommentKind::CommitMessage => false,
        }
    }

    /// Whether the comment asks the work to change before it is submitted: a change request,
    /// whoever wrote it.
    pub fn is_change_request(self) -> bool {
        match self {
            CommentKind::ChangeRequest | CommentKind::CheckFailure => true,
            CommentKind::Plain | CommentKind::Blocker | CommentKind::CommitMessage => false,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            CommentKind::Plain => "comment",
            CommentKind::Blocker => "blocker",
            CommentKind::ChangeRequest | CommentKind::CheckFailure => "change_request",
            CommentKind::CommitMessage => "commit_message",
        }
    }

    /// The name for reading: words, not an identifier.
    pub fn label(self) -> String {
        self.name().replace('_', " ")
    }
}

/// A session starts. Its id is the id of this event, and the agent is one of the acting principal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStarted {
    pub agent: AgentName,
    pub task: TaskId,
    pub role: SessionRole,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEnded {
    pub session: SessionId,
    pub reason: EndReason,
    /// The comment on the item that says why, written just before.
    pub because: Option<CommentId>,
    /// For a work session, where its branch was when it ended, whatever the reason: the commit a
    /// submission hands in. `None` when the branch has no commits of its own. Set by the daemon
    /// after it imported the commit.
    pub head: Option<CommitId>,
}

/// What a session used, counted from its transcript by the daemon of the device that ran it, once
/// the session ended. A later count of the same session replaces it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub session: SessionId,
    pub usage: Usage,
}

/// Where the time of a session's turns went, counted with its `SessionUsage` from the same pass
/// over the transcript. A later count of the same session replaces it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTime {
    pub session: SessionId,
    pub tool_time: ToolTime,
}

/// What a run of the policy's checks on the merge of an item's work took, written by the daemon
/// that ran it once the run ended. Durations only: what a check printed is about one machine's
/// toolchain, and stays in its log there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub task: TaskId,
    pub stage: CheckStage,
    /// How long the run waited for the check worktree, which another run held.
    pub waited_ms: u64,
    /// The checks of the policy, in its order.
    pub checks: Vec<CheckTime>,
}

/// When checks run, which decides their turn in the check worktree: a merge waits for less.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStage {
    /// As `session` submitted the work, before anyone reviewed it.
    Submission { session: SessionId },
    /// Before the target moves.
    Merge,
}

/// One check of a run, and what came of it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckTime {
    pub name: CommandName,
    pub outcome: CheckOutcome,
}

/// What a check did on the merge result, and for how long.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Passed {
        ms: u64,
    },
    Failed {
        ms: u64,
        /// How long it then ran on the target's own tree, to tell whose fault the failure is;
        /// `None` when it did not run there: the merge result was that tree, or it passed there
        /// before.
        target_ms: Option<u64>,
    },
    /// Stopped at its timeout.
    TimedOut {
        ms: u64,
    },
    /// Not run: it passed on the same tree, in the same sandbox, before.
    Skipped,
}

impl CheckOutcome {
    /// How long the check ran, on the merge result and on the target's tree.
    pub fn ms(&self) -> u64 {
        match *self {
            CheckOutcome::Passed { ms } | CheckOutcome::TimedOut { ms } => ms,
            CheckOutcome::Failed { ms, target_ms } => ms.saturating_add(target_ms.unwrap_or(0)),
            CheckOutcome::Skipped => 0,
        }
    }
}

/// The verdict of a review session or of a principal on the work submitted for an item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reviewed {
    pub task: TaskId,
    /// The submitted commit, or `None` for work submitted without commits.
    pub commit: Option<CommitId>,
    pub verdict: Verdict,
    /// The comment on the item that says why, written just before.
    pub because: Option<CommentId>,
    /// Set on a `RequestChanges` of an agent's review that the review level's `max_rounds` stops:
    /// the rounds of changes requested by agent reviews the item had since the principal last
    /// acted on it. The item stays in review for the principal instead of going back to work.
    pub round_limit_reached: Option<u32>,
}

/// The reviewed commit of an item went into the target branch as `commit`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merged {
    pub task: TaskId,
    pub reviewed: CommitId,
    pub commit: CommitId,
    /// The target branch it went into.
    pub target: BranchName,
    /// The tip of the target the merge moved it from: a link of the target's chain. `None` for a
    /// merge that did not move the target, as one found landed already, and in merges from
    /// before the target was a chain.
    pub onto: Option<CommitId>,
}

/// The branch `target` moved from `onto` to `commit` by other than a merge: a push of the principal
/// to the device's `<wf>/git`, as its daemon saw it. A link of the target's chain, like a merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetMoved {
    pub target: BranchName,
    pub commit: CommitId,
    pub onto: CommitId,
}

/// The device that writes it claims the merge of the reviewed `commit` of `item`: of the claims on
/// it, the earliest by `(hlc, EventId)` whose device is still there makes the merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeClaimed {
    pub task: TaskId,
    pub commit: CommitId,
}

/// A principal has read the mentions on `item` up to the comment `up_to`, that one included: they
/// leave the inbox without an answer, and a mention written after it still waits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MentionsRead {
    pub item: ItemId,
    pub up_to: CommentId,
}

/// A principal has read `item`, a draft of an agent of theirs, and leaves it a draft: it leaves their
/// inbox for good.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftRead {
    pub item: ItemId,
}

/// Pauses work on what `scope` covers until a `HoldLifted` names this event (SPEC §9, Holds).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldPlaced {
    pub scope: HoldScope,
    /// Why, for whoever sees the hold.
    pub note: Option<String>,
}

/// Lifts the hold that the `HoldPlaced` with this id placed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldLifted {
    pub hold: EventId,
}

/// Removes a device from the workforce. What the device wrote counts only as far as it is in the
/// causal past of this event; the rest is void (SPEC §6, Void events). Signed by the principal of
/// the device, or by an owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRemoved {
    pub device: DeviceKey,
    /// The device that writes the event. The signature covers only the workforce and this
    /// statement, so without it any device of the signer could write an old signed removal into
    /// an event with a smaller causal past, which would void more of what `device` wrote.
    pub written_by: DeviceKey,
}

/// Makes a member an owner. Signed by the founder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerAdded {
    pub principal: PrincipalKey,
    /// The `hlc` of the event that carries this, so that an old addition cannot give the role
    /// again after it was taken back.
    pub hlc: Hlc,
}

/// Takes the role of an owner back; the principal stays a member. What they wrote as an owner
/// counts only as far as it is in the causal past of this event; the rest is void (SPEC §6, Void
/// events). Signed by the founder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerRemoved {
    pub principal: PrincipalKey,
    /// The `hlc` of the event that carries this, so that an old removal cannot take the role
    /// again after it was given back.
    pub hlc: Hlc,
    /// The device that writes the event, for the reason [`DeviceRemoved::written_by`] gives.
    pub written_by: DeviceKey,
}

/// Removes a member from the workforce with all their devices, also one that joins later with an
/// invite of theirs. What was written as them, by whatever device, counts only as far as it is in the
/// causal past of this event; the rest is void (SPEC §6, Void events). Signed by an owner; for an
/// owner, by the founder.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRemoved {
    pub principal: PrincipalKey,
    /// The device that writes the event, for the reason [`DeviceRemoved::written_by`] gives.
    pub written_by: DeviceKey,
}

/// A statement that only an owner makes, as [`EventBody::signed_as_owner`] finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignedAsOwner {
    pub signer: PrincipalKey,
    /// What the owner does with it, such as `renames the workforce`.
    pub does: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EventBody {
    Genesis(Signed<Genesis>),
    PolicySet(Signed<PolicySet>),
    AgentDefined(AgentDefined),
    AgentRemoved(AgentRemoved),
    InviteCreated(Signed<InviteCreated>),
    DeviceBound(DeviceBound),
    DeviceProfile(DeviceProfile),
    ForkAnnounced(Signed<ForkAnnounced>),
    TaskCreated(TaskCreated),
    TaskEdited(TaskEdited),
    TaskMoved(TaskMoved),
    TaskLinked(TaskLinked),
    ItemArchived(ItemRef),
    ItemUnarchived(ItemRef),
    Commented(Commented),
    SessionStarted(SessionStarted),
    SessionEnded(SessionEnded),
    Reviewed(Reviewed),
    Merged(Merged),
    TargetMoved(TargetMoved),
    MergeClaimed(MergeClaimed),
    WorkforceRenamed(Signed<WorkforceRenamed>),
    SessionUsage(SessionUsage),
    MentionsRead(MentionsRead),
    MemberJoined(MemberJoined),
    SessionTime(SessionTime),
    CheckRun(CheckRun),
    BundleCreated(BundleCreated),
    BundleEdited(BundleEdited),
    BundleMoved(BundleMoved),
    HoldPlaced(HoldPlaced),
    HoldLifted(HoldLifted),
    DraftRead(DraftRead),
    DeviceRemoved(Signed<DeviceRemoved>),
    OwnerAdded(Signed<OwnerAdded>),
    OwnerRemoved(Signed<OwnerRemoved>),
    MemberRemoved(Signed<MemberRemoved>),
    /// A body from a newer peer: its tag is not known here, or its payload does not decode, as with
    /// a variant this version lacks. Stored and relayed byte for byte, ignored by the fold.
    Unknown {
        tag: u16,
        payload: Vec<u8>,
    },
}

/// One tag per body, in the order of [`EventBody`]. A body whose layout changes before v1 is a
/// format break (SPEC §17.7): a new event version, and `wf import --resign` from an export.
mod tag {
    pub const GENESIS: u16 = 1;
    pub const POLICY_SET: u16 = 2;
    pub const AGENT_DEFINED: u16 = 3;
    pub const AGENT_REMOVED: u16 = 4;
    pub const INVITE_CREATED: u16 = 5;
    pub const DEVICE_BOUND: u16 = 6;
    pub const DEVICE_PROFILE: u16 = 7;
    pub const FORK_ANNOUNCED: u16 = 8;
    pub const TASK_CREATED: u16 = 9;
    pub const TASK_EDITED: u16 = 10;
    pub const TASK_MOVED: u16 = 11;
    pub const TASK_LINKED: u16 = 12;
    pub const ITEM_ARCHIVED: u16 = 13;
    pub const ITEM_UNARCHIVED: u16 = 14;
    pub const COMMENTED: u16 = 15;
    pub const SESSION_STARTED: u16 = 16;
    pub const SESSION_ENDED: u16 = 17;
    pub const REVIEWED: u16 = 18;
    pub const MERGED: u16 = 19;
    pub const TARGET_MOVED: u16 = 20;
    pub const MERGE_CLAIMED: u16 = 21;
    pub const WORKFORCE_RENAMED: u16 = 22;
    pub const SESSION_USAGE: u16 = 23;
    pub const MENTIONS_READ: u16 = 24;
    pub const MEMBER_JOINED: u16 = 25;
    pub const SESSION_TIME: u16 = 26;
    pub const CHECK_RUN: u16 = 27;
    pub const BUNDLE_CREATED: u16 = 28;
    pub const BUNDLE_EDITED: u16 = 29;
    pub const BUNDLE_MOVED: u16 = 30;
    pub const HOLD_PLACED: u16 = 31;
    pub const HOLD_LIFTED: u16 = 32;
    pub const DRAFT_READ: u16 = 33;
    pub const DEVICE_REMOVED: u16 = 34;
    pub const OWNER_ADDED: u16 = 35;
    pub const OWNER_REMOVED: u16 = 36;
    pub const MEMBER_REMOVED: u16 = 37;
}

/// The wire form of a body: an explicit tag and a length-prefixed payload, so a peer can
/// carry bodies it does not understand without losing a byte.
#[derive(Serialize, Deserialize)]
struct TaggedBody {
    tag: u16,
    payload: Vec<u8>,
}

impl EventBody {
    pub fn name(&self) -> &'static str {
        match self {
            EventBody::Genesis(_) => "Genesis",
            EventBody::PolicySet(_) => "PolicySet",
            EventBody::AgentDefined(_) => "AgentDefined",
            EventBody::AgentRemoved(_) => "AgentRemoved",
            EventBody::InviteCreated(_) => "InviteCreated",
            EventBody::DeviceBound(_) => "DeviceBound",
            EventBody::DeviceProfile(_) => "DeviceProfile",
            EventBody::ForkAnnounced(_) => "ForkAnnounced",
            EventBody::TaskCreated(_) => "TaskCreated",
            EventBody::TaskEdited(_) => "TaskEdited",
            EventBody::TaskMoved(_) => "TaskMoved",
            EventBody::TaskLinked(_) => "TaskLinked",
            EventBody::ItemArchived(_) => "ItemArchived",
            EventBody::ItemUnarchived(_) => "ItemUnarchived",
            EventBody::Commented(_) => "Commented",
            EventBody::SessionStarted(_) => "SessionStarted",
            EventBody::SessionEnded(_) => "SessionEnded",
            EventBody::Reviewed(_) => "Reviewed",
            EventBody::Merged(_) => "Merged",
            EventBody::TargetMoved(_) => "TargetMoved",
            EventBody::MergeClaimed(_) => "MergeClaimed",
            EventBody::WorkforceRenamed(_) => "WorkforceRenamed",
            EventBody::SessionUsage(_) => "SessionUsage",
            EventBody::SessionTime(_) => "SessionTime",
            EventBody::CheckRun(_) => "CheckRun",
            EventBody::MentionsRead(_) => "MentionsRead",
            EventBody::MemberJoined(_) => "MemberJoined",
            EventBody::BundleCreated(_) => "BundleCreated",
            EventBody::BundleEdited(_) => "BundleEdited",
            EventBody::BundleMoved(_) => "BundleMoved",
            EventBody::HoldPlaced(_) => "HoldPlaced",
            EventBody::HoldLifted(_) => "HoldLifted",
            EventBody::DraftRead(_) => "DraftRead",
            EventBody::DeviceRemoved(_) => "DeviceRemoved",
            EventBody::OwnerAdded(_) => "OwnerAdded",
            EventBody::OwnerRemoved(_) => "OwnerRemoved",
            EventBody::MemberRemoved(_) => "MemberRemoved",
            EventBody::Unknown { .. } => "Unknown",
        }
    }

    /// The invite a body redeems to bind its author, a new device, to a principal.
    pub fn redeemed_invite(&self) -> Option<EventId> {
        match self {
            EventBody::DeviceBound(bound) => Some(bound.invite),
            EventBody::MemberJoined(joined) => Some(joined.invite),
            EventBody::Genesis(_)
            | EventBody::PolicySet(_)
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
            | EventBody::SessionStarted(_)
            | EventBody::SessionEnded(_)
            | EventBody::Reviewed(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::CheckRun(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::BundleCreated(_)
            | EventBody::BundleEdited(_)
            | EventBody::BundleMoved(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. } => None,
        }
    }

    /// The `hlc` a signed statement in the body names for the event that carries it.
    pub fn signed_hlc(&self) -> Option<Hlc> {
        match self {
            EventBody::PolicySet(signed) => Some(signed.statement.hlc),
            EventBody::WorkforceRenamed(signed) => Some(signed.statement.hlc),
            EventBody::OwnerAdded(signed) => Some(signed.statement.hlc),
            EventBody::OwnerRemoved(signed) => Some(signed.statement.hlc),
            EventBody::Genesis(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::TaskCreated(_)
            | EventBody::TaskEdited(_)
            | EventBody::TaskMoved(_)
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
            | EventBody::CheckRun(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::MemberJoined(_)
            | EventBody::BundleCreated(_)
            | EventBody::BundleEdited(_)
            | EventBody::BundleMoved(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. } => None,
        }
    }

    /// The statement in the body if only an owner makes it, whatever it is about. A
    /// `DeviceRemoved` is not one: a member removes their own devices.
    pub fn signed_as_owner(&self) -> Option<SignedAsOwner> {
        let by = |signer, does| Some(SignedAsOwner { signer, does });
        match self {
            EventBody::PolicySet(signed) => by(signed.signer, "sets the policy"),
            EventBody::WorkforceRenamed(signed) => by(signed.signer, "renames the workforce"),
            EventBody::ForkAnnounced(signed) => by(signed.signer, "announces a fork"),
            EventBody::MemberRemoved(signed) => by(signed.signer, "removes a member"),
            EventBody::InviteCreated(signed) => match signed.statement.kind {
                InviteKind::Member { .. } => by(signed.signer, "invites a member"),
                InviteKind::Replacement { .. } => by(signed.signer, "replaces a member's key"),
                InviteKind::Device => None,
            },
            EventBody::Genesis(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::DeviceBound(_)
            | EventBody::DeviceProfile(_)
            | EventBody::TaskCreated(_)
            | EventBody::TaskEdited(_)
            | EventBody::TaskMoved(_)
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
            | EventBody::CheckRun(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::MemberJoined(_)
            | EventBody::BundleCreated(_)
            | EventBody::BundleEdited(_)
            | EventBody::BundleMoved(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::Unknown { .. } => None,
        }
    }

    /// Serializes what the body carries, without the tag of the wire form: for reading, such as
    /// in `wf export`, not for hashing or signing.
    pub fn serialize_payload<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match self {
            EventBody::Genesis(body) => body.serialize(serializer),
            EventBody::PolicySet(body) => body.serialize(serializer),
            EventBody::AgentDefined(body) => body.serialize(serializer),
            EventBody::AgentRemoved(body) => body.serialize(serializer),
            EventBody::InviteCreated(body) => body.serialize(serializer),
            EventBody::DeviceBound(body) => body.serialize(serializer),
            EventBody::DeviceProfile(body) => body.serialize(serializer),
            EventBody::ForkAnnounced(body) => body.serialize(serializer),
            EventBody::TaskCreated(body) => body.serialize(serializer),
            EventBody::TaskEdited(body) => body.serialize(serializer),
            EventBody::TaskMoved(body) => body.serialize(serializer),
            EventBody::TaskLinked(body) => body.serialize(serializer),
            EventBody::ItemArchived(body) => body.serialize(serializer),
            EventBody::ItemUnarchived(body) => body.serialize(serializer),
            EventBody::Commented(body) => body.serialize(serializer),
            EventBody::SessionStarted(body) => body.serialize(serializer),
            EventBody::SessionEnded(body) => body.serialize(serializer),
            EventBody::Reviewed(body) => body.serialize(serializer),
            EventBody::Merged(body) => body.serialize(serializer),
            EventBody::TargetMoved(body) => body.serialize(serializer),
            EventBody::MergeClaimed(body) => body.serialize(serializer),
            EventBody::WorkforceRenamed(body) => body.serialize(serializer),
            EventBody::SessionUsage(body) => body.serialize(serializer),
            EventBody::MentionsRead(body) => body.serialize(serializer),
            EventBody::MemberJoined(body) => body.serialize(serializer),
            EventBody::SessionTime(body) => body.serialize(serializer),
            EventBody::CheckRun(body) => body.serialize(serializer),
            EventBody::BundleCreated(body) => body.serialize(serializer),
            EventBody::BundleEdited(body) => body.serialize(serializer),
            EventBody::BundleMoved(body) => body.serialize(serializer),
            EventBody::HoldPlaced(body) => body.serialize(serializer),
            EventBody::HoldLifted(body) => body.serialize(serializer),
            EventBody::DraftRead(body) => body.serialize(serializer),
            EventBody::DeviceRemoved(body) => body.serialize(serializer),
            EventBody::OwnerAdded(body) => body.serialize(serializer),
            EventBody::OwnerRemoved(body) => body.serialize(serializer),
            EventBody::MemberRemoved(body) => body.serialize(serializer),
            EventBody::Unknown { tag, payload } => (tag, payload).serialize(serializer),
        }
    }

    fn to_tagged(&self) -> Result<TaggedBody, EncodingError> {
        let (tag, payload) = match self {
            EventBody::Genesis(body) => (tag::GENESIS, encoding::encode(body)?),
            EventBody::PolicySet(body) => (tag::POLICY_SET, encoding::encode(body)?),
            EventBody::AgentDefined(body) => (tag::AGENT_DEFINED, encoding::encode(body)?),
            EventBody::AgentRemoved(body) => (tag::AGENT_REMOVED, encoding::encode(body)?),
            EventBody::InviteCreated(body) => (tag::INVITE_CREATED, encoding::encode(body)?),
            EventBody::DeviceBound(body) => (tag::DEVICE_BOUND, encoding::encode(body)?),
            EventBody::DeviceProfile(body) => (tag::DEVICE_PROFILE, encoding::encode(body)?),
            EventBody::ForkAnnounced(body) => (tag::FORK_ANNOUNCED, encoding::encode(body)?),
            EventBody::TaskCreated(body) => (tag::TASK_CREATED, encoding::encode(body)?),
            EventBody::TaskEdited(body) => (tag::TASK_EDITED, encoding::encode(body)?),
            EventBody::TaskMoved(body) => (tag::TASK_MOVED, encoding::encode(body)?),
            EventBody::TaskLinked(body) => (tag::TASK_LINKED, encoding::encode(body)?),
            EventBody::ItemArchived(body) => (tag::ITEM_ARCHIVED, encoding::encode(body)?),
            EventBody::ItemUnarchived(body) => (tag::ITEM_UNARCHIVED, encoding::encode(body)?),
            EventBody::Commented(body) => (tag::COMMENTED, encoding::encode(body)?),
            EventBody::SessionStarted(body) => (tag::SESSION_STARTED, encoding::encode(body)?),
            EventBody::SessionEnded(body) => (tag::SESSION_ENDED, encoding::encode(body)?),
            EventBody::Reviewed(body) => (tag::REVIEWED, encoding::encode(body)?),
            EventBody::Merged(body) => (tag::MERGED, encoding::encode(body)?),
            EventBody::TargetMoved(body) => (tag::TARGET_MOVED, encoding::encode(body)?),
            EventBody::MergeClaimed(body) => (tag::MERGE_CLAIMED, encoding::encode(body)?),
            EventBody::WorkforceRenamed(body) => (tag::WORKFORCE_RENAMED, encoding::encode(body)?),
            EventBody::SessionUsage(body) => (tag::SESSION_USAGE, encoding::encode(body)?),
            EventBody::MentionsRead(body) => (tag::MENTIONS_READ, encoding::encode(body)?),
            EventBody::MemberJoined(body) => (tag::MEMBER_JOINED, encoding::encode(body)?),
            EventBody::SessionTime(body) => (tag::SESSION_TIME, encoding::encode(body)?),
            EventBody::CheckRun(body) => (tag::CHECK_RUN, encoding::encode(body)?),
            EventBody::BundleCreated(body) => (tag::BUNDLE_CREATED, encoding::encode(body)?),
            EventBody::BundleEdited(body) => (tag::BUNDLE_EDITED, encoding::encode(body)?),
            EventBody::BundleMoved(body) => (tag::BUNDLE_MOVED, encoding::encode(body)?),
            EventBody::HoldPlaced(body) => (tag::HOLD_PLACED, encoding::encode(body)?),
            EventBody::HoldLifted(body) => (tag::HOLD_LIFTED, encoding::encode(body)?),
            EventBody::DraftRead(body) => (tag::DRAFT_READ, encoding::encode(body)?),
            EventBody::DeviceRemoved(body) => (tag::DEVICE_REMOVED, encoding::encode(body)?),
            EventBody::OwnerAdded(body) => (tag::OWNER_ADDED, encoding::encode(body)?),
            EventBody::OwnerRemoved(body) => (tag::OWNER_REMOVED, encoding::encode(body)?),
            EventBody::MemberRemoved(body) => (tag::MEMBER_REMOVED, encoding::encode(body)?),
            EventBody::Unknown { tag, payload } => (*tag, payload.clone()),
        };
        Ok(TaggedBody { tag, payload })
    }

    /// Never fails: what this version cannot read is [`EventBody::Unknown`], under its tag.
    fn from_tagged(tagged: TaggedBody) -> Self {
        match Self::decode_known(&tagged) {
            Ok(Some(body)) => body,
            Ok(None) | Err(_) => EventBody::Unknown {
                tag: tagged.tag,
                payload: tagged.payload,
            },
        }
    }

    /// `None` for a tag this version does not know.
    fn decode_known(tagged: &TaggedBody) -> Result<Option<Self>, EncodingError> {
        let payload = tagged.payload.as_slice();
        Ok(Some(match tagged.tag {
            tag::GENESIS => EventBody::Genesis(encoding::decode(payload)?),
            tag::POLICY_SET => EventBody::PolicySet(encoding::decode(payload)?),
            tag::AGENT_DEFINED => EventBody::AgentDefined(encoding::decode(payload)?),
            tag::AGENT_REMOVED => EventBody::AgentRemoved(encoding::decode(payload)?),
            tag::INVITE_CREATED => EventBody::InviteCreated(encoding::decode(payload)?),
            tag::DEVICE_BOUND => EventBody::DeviceBound(encoding::decode(payload)?),
            tag::DEVICE_PROFILE => EventBody::DeviceProfile(encoding::decode(payload)?),
            tag::FORK_ANNOUNCED => EventBody::ForkAnnounced(encoding::decode(payload)?),
            tag::TASK_CREATED => EventBody::TaskCreated(encoding::decode(payload)?),
            tag::TASK_EDITED => EventBody::TaskEdited(encoding::decode(payload)?),
            tag::TASK_MOVED => EventBody::TaskMoved(encoding::decode(payload)?),
            tag::TASK_LINKED => EventBody::TaskLinked(encoding::decode(payload)?),
            tag::ITEM_ARCHIVED => EventBody::ItemArchived(encoding::decode(payload)?),
            tag::ITEM_UNARCHIVED => EventBody::ItemUnarchived(encoding::decode(payload)?),
            tag::COMMENTED => EventBody::Commented(encoding::decode(payload)?),
            tag::SESSION_STARTED => EventBody::SessionStarted(encoding::decode(payload)?),
            tag::SESSION_ENDED => EventBody::SessionEnded(encoding::decode(payload)?),
            tag::REVIEWED => EventBody::Reviewed(encoding::decode(payload)?),
            tag::MERGED => EventBody::Merged(encoding::decode(payload)?),
            tag::TARGET_MOVED => EventBody::TargetMoved(encoding::decode(payload)?),
            tag::MERGE_CLAIMED => EventBody::MergeClaimed(encoding::decode(payload)?),
            tag::WORKFORCE_RENAMED => EventBody::WorkforceRenamed(encoding::decode(payload)?),
            tag::SESSION_USAGE => EventBody::SessionUsage(encoding::decode(payload)?),
            tag::MENTIONS_READ => EventBody::MentionsRead(encoding::decode(payload)?),
            tag::MEMBER_JOINED => EventBody::MemberJoined(encoding::decode(payload)?),
            tag::SESSION_TIME => EventBody::SessionTime(encoding::decode(payload)?),
            tag::CHECK_RUN => EventBody::CheckRun(encoding::decode(payload)?),
            tag::BUNDLE_CREATED => EventBody::BundleCreated(encoding::decode(payload)?),
            tag::BUNDLE_EDITED => EventBody::BundleEdited(encoding::decode(payload)?),
            tag::BUNDLE_MOVED => EventBody::BundleMoved(encoding::decode(payload)?),
            tag::HOLD_PLACED => EventBody::HoldPlaced(encoding::decode(payload)?),
            tag::HOLD_LIFTED => EventBody::HoldLifted(encoding::decode(payload)?),
            tag::DRAFT_READ => EventBody::DraftRead(encoding::decode(payload)?),
            tag::DEVICE_REMOVED => EventBody::DeviceRemoved(encoding::decode(payload)?),
            tag::OWNER_ADDED => EventBody::OwnerAdded(encoding::decode(payload)?),
            tag::OWNER_REMOVED => EventBody::OwnerRemoved(encoding::decode(payload)?),
            tag::MEMBER_REMOVED => EventBody::MemberRemoved(encoding::decode(payload)?),
            _ => return Ok(None),
        }))
    }
}

impl Serialize for EventBody {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_tagged()
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EventBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        TaggedBody::deserialize(deserializer).map(EventBody::from_tagged)
    }
}

/// Everything the author signs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventContent {
    pub v: u16,
    /// `None` only for genesis, whose id becomes the workforce id.
    pub workforce: Option<WorkforceId>,
    pub author: DeviceKey,
    pub actor: Actor,
    /// Per author, starting at 1. A feed that forks (equivocation) has several events per `seq`.
    pub seq: u64,
    /// The author's event with `seq - 1`. `None` exactly when `seq` is 1.
    pub prev: Option<EventId>,
    /// Heads the author had seen when writing.
    pub deps: Vec<EventId>,
    pub hlc: Hlc,
    pub body: EventBody,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub content: EventContent,
    sig: Signature,
}

impl Event {
    pub fn encode(&self) -> Result<Vec<u8>, EncodingError> {
        encoding::encode(self)
    }

    /// Refuses an event of another version before its body, whose tags only mean something in
    /// its own version.
    pub fn decode(bytes: &[u8]) -> Result<Self, EncodingError> {
        let version: u16 = encoding::decode_leading(bytes)?;
        match version.cmp(&EVENT_VERSION) {
            std::cmp::Ordering::Less => Err(EncodingError::OlderEvent(version)),
            std::cmp::Ordering::Greater => Err(EncodingError::NewerEvent(version)),
            std::cmp::Ordering::Equal => encoding::decode(bytes),
        }
    }

    /// Signs arbitrary content. Normal code goes through [`EventBuilder`], which fills the
    /// envelope consistently; this exists for tools and for tests that forge invalid events.
    pub fn sign_content(content: EventContent, signer: &DeviceSigner) -> Result<Self, EventError> {
        let sig = signer.sign_event(&encoding::encode(&content)?);
        Ok(Event { content, sig })
    }

    pub fn id(&self) -> EventId {
        EventId::of(&self.encode().expect("events always encode"))
    }

    pub fn verify_signature(&self) -> Result<(), EventError> {
        let encoded = encoding::encode(&self.content)?;
        Ok(self.content.author.verify_event(&encoded, &self.sig)?)
    }

    /// Every event this one must follow: its `prev` and its `deps`.
    pub fn causal_parents(&self) -> impl Iterator<Item = EventId> + '_ {
        self.content.prev.iter().chain(&self.content.deps).copied()
    }
}

/// Fills in the envelope fields that depend on what the author has seen.
#[derive(Clone, Debug)]
pub struct EventBuilder {
    pub(crate) workforce: Option<WorkforceId>,
    pub(crate) author: DeviceKey,
    pub(crate) actor: Actor,
    pub(crate) seq: u64,
    pub(crate) prev: Option<EventId>,
    pub(crate) deps: Vec<EventId>,
    pub(crate) hlc: Hlc,
}

impl EventBuilder {
    /// The `hlc` the event will have, for statements that must name it.
    pub fn hlc(&self) -> Hlc {
        self.hlc
    }

    /// Gives the event the `hlc` a statement in its body already names. Admission refuses it when
    /// it does not come after the parents of the event.
    pub fn with_hlc(mut self, hlc: Hlc) -> Self {
        self.hlc = hlc;
        self
    }

    /// The first event of a new workforce.
    pub fn genesis(author: DeviceKey, actor: Actor, now_ms: u64) -> Self {
        Self {
            workforce: None,
            author,
            actor,
            seq: 1,
            prev: None,
            deps: Vec::new(),
            hlc: Hlc::next_after(Hlc::ZERO, now_ms.min(u64::MAX - 1))
                .expect("a clock below the maximum has a successor of ZERO"),
        }
    }

    /// Names an event the author depends on even though it is not a head, such as the invite a
    /// `DeviceBound` or a `MemberJoined` redeems.
    pub fn depending_on(mut self, event: EventId) -> Self {
        self.deps.push(event);
        self
    }

    pub fn sign(self, signer: &DeviceSigner, body: EventBody) -> Result<Event, EventError> {
        if signer.key() != self.author {
            return Err(EventError::SignerMismatch);
        }
        let mut deps = self.deps;
        deps.sort();
        deps.dedup();
        let content = EventContent {
            v: EVENT_VERSION,
            workforce: self.workforce,
            author: self.author,
            actor: self.actor,
            seq: self.seq,
            prev: self.prev,
            deps,
            hlc: self.hlc,
            body,
        };
        Event::sign_content(content, signer)
    }
}

#[cfg(test)]
mod golden_bodies;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::{PrincipalSigner, Signed};
    use crate::name::Handle;

    fn signers() -> (PrincipalSigner, DeviceSigner) {
        (
            PrincipalSigner::from_bytes(&[1; 32]).unwrap(),
            DeviceSigner::from_bytes(&[2; 32]).unwrap(),
        )
    }

    pub(crate) fn genesis_event() -> Event {
        let (principal, device) = signers();
        let seed = MemberSeed {
            principal: principal.key(),
            handle: Handle::new("ada").unwrap(),
            devices: vec![device.key()],
            previous: vec![],
        };
        let genesis = Genesis {
            name: "demo".into(),
            founder: seed,
            members: vec![],
            // Fixed text, so the golden event pins the encoding, not the default policy.
            policy: "[merge]\ntarget = \"main\"\n".into(),
            forked_from: None,
        };
        let body = EventBody::Genesis(Signed::sign(&principal, None, genesis).unwrap());
        EventBuilder::genesis(device.key(), Actor::Principal(principal.key()), 1_000)
            .sign(&device, body)
            .unwrap()
    }

    #[test]
    fn golden_genesis_event() {
        let event = genesis_event();
        let encoded = event.encode().unwrap();
        assert_eq!(
            (encoded.len(), event.id().to_string()),
            (GOLDEN_LEN, GOLDEN_ID.to_string())
        );
    }

    #[test]
    fn a_comment_on_lines_reads_with_where_they_are_and_the_lines_above_it() {
        let comment = Commented {
            kind: CommentKind::ChangeRequest,
            lines: Some(LineAnchor {
                commit: CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap()),
                path: "src/lib.rs".into(),
                side: DiffSide::New,
                first: 12,
                last: 13,
                quote: "+fn parse_lazily() {}\n fn main() {}".into(),
            }),
            ..Commented::plain(ItemId::from_bytes([1; 32]), "Keep the old name.")
        };
        assert_eq!(
            comment.text_with_lines(),
            "src/lib.rs:12-13 at 00112233:\n    +fn parse_lazily() {}\n     fn main() {}\n\nKeep the old name."
        );
    }

    #[test]
    fn an_event_of_another_version_is_refused_before_its_body() {
        let (_, device) = signers();
        let mut content = genesis_event().content;
        for (version, written_by) in [(1, "an older"), (EVENT_VERSION + 1, "a newer")] {
            content.v = version;
            let bytes = Event::sign_content(content.clone(), &device)
                .unwrap()
                .encode()
                .unwrap();
            let error = Event::decode(&bytes).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("an event of version {version}, written by {written_by} wf")
            );
        }
    }

    const GOLDEN_LEN: usize = 343;
    const GOLDEN_ID: &str = "swsdrn4flu5nx6luencm2mcej3xvy35za3byyxqg25c5kjfihpmq";

    #[test]
    fn round_trips_and_verifies() {
        let event = genesis_event();
        let decoded = Event::decode(&event.encode().unwrap()).unwrap();
        assert_eq!(decoded, event);
        assert_eq!(decoded.id(), event.id());
        decoded.verify_signature().unwrap();
    }

    #[test]
    fn tampering_breaks_the_signature() {
        let mut event = genesis_event();
        event.content.hlc = Hlc::next_after(event.content.hlc, 5_000).unwrap();
        assert!(event.verify_signature().is_err());
    }

    #[test]
    fn signer_must_be_the_author() {
        let (principal, _) = signers();
        let other = DeviceSigner::from_bytes(&[3; 32]).unwrap();
        let builder = EventBuilder::genesis(
            DeviceSigner::from_bytes(&[2; 32]).unwrap().key(),
            Actor::Principal(principal.key()),
            1,
        );
        let body = EventBody::Unknown {
            tag: 999,
            payload: vec![],
        };
        assert!(matches!(
            builder.sign(&other, body),
            Err(EventError::SignerMismatch)
        ));
    }

    #[test]
    fn unknown_bodies_round_trip_byte_for_byte() {
        let (principal, device) = signers();
        let body = EventBody::Unknown {
            tag: 4242,
            payload: vec![9, 8, 7, 6],
        };
        let event = EventBuilder::genesis(device.key(), Actor::Principal(principal.key()), 1)
            .sign(&device, body.clone())
            .unwrap();
        let bytes = event.encode().unwrap();
        let decoded = Event::decode(&bytes).unwrap();
        assert_eq!(decoded.content.body, body);
        assert_eq!(decoded.encode().unwrap(), bytes);
        assert_eq!(decoded.id(), event.id());
        decoded.verify_signature().unwrap();
    }

    /// A newer version may add a variant to a body this one knows, such as a kind of comment.
    #[test]
    fn a_known_tag_with_a_payload_that_does_not_decode_round_trips_as_unknown() {
        let (principal, device) = signers();
        let mut payload = encoding::encode(&BundleMoved {
            bundle: BundleId::from_bytes([7; 32]),
            to: BundleState::Draft,
            because: None,
        })
        .unwrap();
        let state = payload.len() - 2;
        payload[state] = 99;
        let body = EventBody::Unknown {
            tag: tag::BUNDLE_MOVED,
            payload,
        };
        let event = EventBuilder::genesis(device.key(), Actor::Principal(principal.key()), 1)
            .sign(&device, body.clone())
            .unwrap();
        let bytes = event.encode().unwrap();
        let decoded = Event::decode(&bytes).unwrap();
        assert_eq!(decoded.content.body, body);
        assert_eq!(decoded.encode().unwrap(), bytes);
        decoded.verify_signature().unwrap();
    }
}
