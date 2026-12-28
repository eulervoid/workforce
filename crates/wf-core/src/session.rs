//! Sessions: one attempt by one agent at one item, on one device. The types here are what the
//! events carry; [`Session`] is what the fold makes of them.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::crdt::{Lww, Stamp};
use crate::id::{CommentId, HashVisitor, SessionId, TaskId};
use crate::identity::{Actor, AgentId, DeviceKey, PrincipalKey};
use crate::name::ReviewStepName;
use crate::usage::{ToolTime, Usage};

const GIT_OID_LEN: usize = 20;
const SHORT_COMMIT_LEN: usize = 8;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a git object id is {} hexadecimal characters", GIT_OID_LEN * 2)]
pub struct GitOidError;

/// The SHA-1 id of a git object.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitOid([u8; GIT_OID_LEN]);

impl GitOid {
    pub const fn from_bytes(bytes: [u8; GIT_OID_LEN]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; GIT_OID_LEN] {
        &self.0
    }
}

impl fmt::Display for GitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&data_encoding::HEXLOWER.encode(&self.0))
    }
}

impl fmt::Debug for GitOid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "GitOid({self})")
    }
}

impl FromStr for GitOid {
    type Err = GitOidError;

    fn from_str(text: &str) -> Result<Self, GitOidError> {
        let bytes = data_encoding::HEXLOWER
            .decode(text.to_ascii_lowercase().as_bytes())
            .map_err(|_| GitOidError)?;
        bytes.try_into().map(Self).map_err(|_| GitOidError)
    }
}

impl Serialize for GitOid {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            serializer.serialize_bytes(&self.0)
        }
    }
}

impl<'de> Deserialize<'de> for GitOid {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let text = String::deserialize(deserializer)?;
            text.parse().map_err(serde::de::Error::custom)
        } else {
            deserializer
                .deserialize_bytes(HashVisitor::<GIT_OID_LEN>)
                .map(GitOid)
        }
    }
}

/// A commit in the repository of the workforce. `Git` is the only version control system.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CommitId {
    Git(GitOid),
}

impl CommitId {
    /// The first characters of the commit, enough to tell it apart on screen.
    pub fn short(&self) -> String {
        let text = self.to_string();
        short_commit(&text).to_string()
    }
}

/// The short form of a commit already written out as text.
pub fn short_commit(commit: &str) -> &str {
    &commit[..commit.len().min(SHORT_COMMIT_LEN)]
}

impl fmt::Display for CommitId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CommitId::Git(oid) => oid.fmt(formatter),
        }
    }
}

/// The snapshot of a work session's work that a comment shows (SPEC §10), which the transcript
/// of the session, on its device, names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommentSnapshot {
    /// The one the session took at `comment`, its own comment on its item.
    Taken {
        session: SessionId,
        comment: crate::id::CommentId,
    },
    /// The last one the session took before it was prompted again after `blocker`, its blocker on
    /// its item: what it parked on, for the comment that resolves the blocker.
    Parked {
        session: SessionId,
        blocker: crate::id::CommentId,
    },
}

impl CommentSnapshot {
    pub fn session(&self) -> SessionId {
        match self {
            Self::Taken { session, .. } | Self::Parked { session, .. } => *session,
        }
    }
}

/// How a diff changes a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Added,
    Deleted,
    Modified,
    /// Moved from `from`, maybe changed too.
    Renamed {
        from: String,
    },
}

/// What a snapshot changed in one file against the session's snapshot before it, as its entry in
/// the transcript lists it (SPEC §10): without the lines, which only the session's device has.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// The path the file has after the change; before it, for a file deleted.
    pub path: String,
    pub change: FileChange,
    pub added: usize,
    pub removed: usize,
}

/// What a snapshot changed against the session's snapshot before it, or for its first against the
/// commit the session started on, as its entry in the transcript records it (SPEC §10).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotChanges {
    /// The tree of the snapshot before, or the commit the session started on.
    pub against: GitOid,
    pub files: Vec<ChangedFile>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SessionRole {
    Work,
    /// A review of what a work session submitted: its commit, or `None` for work submitted
    /// without commits. It takes the step of the review level that has this name, or the one
    /// without a name.
    Review {
        commit: Option<CommitId>,
        step: Option<ReviewStepName>,
    },
    /// Answers or escalates the blockers of the item that wait on a supervisor or on this agent.
    Supervise,
    /// Says what went wrong in the work sessions of the item that did not finish, for the next
    /// attempt: a step of the item's recovery level.
    Diagnose,
}

impl SessionRole {
    /// The role an agent needs for the dispatcher to start it in this one.
    pub fn agent_role(&self) -> AgentRole {
        match self {
            SessionRole::Work => AgentRole::Work,
            SessionRole::Review { .. } => AgentRole::Review,
            SessionRole::Supervise => AgentRole::Supervise,
            SessionRole::Diagnose => AgentRole::Diagnose,
        }
    }

    pub fn name(&self) -> &'static str {
        self.agent_role().name()
    }
}

/// A kind of session the dispatcher starts an agent for: a [`SessionRole`] without what the
/// session is about. What a member of the workforce is, is an [`crate::identity::Role`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AgentRole {
    Work,
    Review,
    /// Also lets the agent lower the review level of a task it worked on.
    Supervise,
    Diagnose,
}

impl AgentRole {
    /// Every role, in the order they are offered.
    pub const ALL: [AgentRole; 4] = [
        AgentRole::Work,
        AgentRole::Review,
        AgentRole::Supervise,
        AgentRole::Diagnose,
    ];

    pub fn name(self) -> &'static str {
        match self {
            AgentRole::Work => "work",
            AgentRole::Review => "review",
            AgentRole::Supervise => "supervise",
            AgentRole::Diagnose => "diagnose",
        }
    }
}

impl fmt::Display for AgentRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("a role is one of work, review, supervise, diagnose")]
pub struct AgentRoleError;

impl FromStr for AgentRole {
    type Err = AgentRoleError;

    fn from_str(text: &str) -> Result<Self, AgentRoleError> {
        match text {
            "work" => Ok(AgentRole::Work),
            "review" => Ok(AgentRole::Review),
            "supervise" => Ok(AgentRole::Supervise),
            "diagnose" => Ok(AgentRole::Diagnose),
            _ => Err(AgentRoleError),
        }
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("an agent has at least one role")]
pub struct NoRoles;

/// The roles of an agent: at least one, as the dispatcher never starts an agent without any.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "BTreeSet<AgentRole>", into = "BTreeSet<AgentRole>")]
pub struct AgentRoles(BTreeSet<AgentRole>);

impl AgentRoles {
    pub fn contains(&self, role: AgentRole) -> bool {
        self.0.contains(&role)
    }

    pub fn iter(&self) -> impl Iterator<Item = AgentRole> + '_ {
        self.0.iter().copied()
    }
}

/// Every role but supervising, which a workforce has few agents for.
impl Default for AgentRoles {
    fn default() -> Self {
        Self::from([AgentRole::Work, AgentRole::Review, AgentRole::Diagnose])
    }
}

impl<const N: usize> From<[AgentRole; N]> for AgentRoles {
    fn from(roles: [AgentRole; N]) -> Self {
        const { assert!(N > 0, "an agent has at least one role") };
        Self(BTreeSet::from(roles))
    }
}

impl TryFrom<BTreeSet<AgentRole>> for AgentRoles {
    type Error = NoRoles;

    fn try_from(roles: BTreeSet<AgentRole>) -> Result<Self, NoRoles> {
        if roles.is_empty() {
            return Err(NoRoles);
        }
        Ok(Self(roles))
    }
}

impl From<AgentRoles> for BTreeSet<AgentRole> {
    fn from(roles: AgentRoles) -> Self {
        roles.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EndReason {
    /// The work is done: the commit it hands in is the `head` of the end.
    Submitted,
    /// A review session gave its verdict.
    Reviewed,
    /// A supervise session resolved or escalated the blockers it was started for.
    Supervised,
    /// The agent gave up, or used up its nudges.
    Released,
    /// Parked for too long, or `max_duration` reached.
    TimedOut,
    /// The harness exited or failed, or the daemon could not run it.
    Failed,
    /// Stopped by the principal, or its item moved on.
    Cancelled,
    /// The daemon that ran it stopped, such as for a restart. Not a failure of the attempt.
    Interrupted,
    /// A diagnose session said what went wrong.
    Diagnosed,
    /// The machine could not carry the session. Not a failure of the attempt: the item is tried
    /// again once the machine is fine.
    MachineFault(MachineFault),
    /// Another device of the principal took over what it claimed, after the lease of its device
    /// ran out. Not a failure of the attempt.
    LeaseExpired,
    /// An earlier claim on the same thing arrived. Not a failure of the attempt.
    Outclaimed,
    /// Its device was removed, by itself or with its member. No event says so: the fold ends the
    /// session by the removal itself. Not a failure of the attempt.
    DeviceRemoved,
}

/// What was wrong with the machine a session ran on, as opposed to with its work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MachineFault {
    /// The harness says its login has lapsed.
    LoginLapsed,
    /// The disk is full.
    NoSpace,
    /// The harness says its usage limit is reached.
    UsageLimit,
    /// The harness could not be started.
    HarnessUnreachable,
    /// No command is known that starts the harness.
    HarnessUnknown,
}

impl MachineFault {
    pub fn name(&self) -> &'static str {
        match self {
            MachineFault::LoginLapsed => "login_lapsed",
            MachineFault::UsageLimit => "usage_limit",
            MachineFault::NoSpace => "no_space",
            MachineFault::HarnessUnreachable => "harness_unreachable",
            MachineFault::HarnessUnknown => "harness_unknown",
        }
    }

    /// The name for reading: words, not an identifier.
    pub fn label(&self) -> String {
        self.name().replace('_', " ")
    }
}

/// What is wrong with a harness, so that none of its sessions can run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum HarnessFault {
    /// The harness says its login has lapsed.
    LoginLapsed,
    /// The harness says its usage limit is reached; it is fine again at the reset.
    UsageLimit,
    /// The harness could not be started.
    Unreachable,
    /// No command is known that starts the harness: neither the machine config nor wf has one.
    Unknown,
}

impl From<HarnessFault> for MachineFault {
    fn from(fault: HarnessFault) -> Self {
        match fault {
            HarnessFault::LoginLapsed => MachineFault::LoginLapsed,
            HarnessFault::UsageLimit => MachineFault::UsageLimit,
            HarnessFault::Unreachable => MachineFault::HarnessUnreachable,
            HarnessFault::Unknown => MachineFault::HarnessUnknown,
        }
    }
}

/// What an end reason makes of the session, for deciding what happens next and for counting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The work was handed in.
    Submitted,
    /// The session did what it was started for, other than handing in work.
    Finished,
    /// The attempt did not finish: the agent gave up, ran out of time or failed.
    Failed,
    /// Interrupted by a restart, cancelled by the principal, ended by a fault of the machine, by
    /// losing its claim or by the removal of its device: no attempt either way.
    Neither,
}

impl EndReason {
    pub fn outcome(&self) -> Outcome {
        match self {
            EndReason::Submitted => Outcome::Submitted,
            EndReason::Reviewed | EndReason::Supervised | EndReason::Diagnosed => Outcome::Finished,
            EndReason::Released | EndReason::TimedOut | EndReason::Failed => Outcome::Failed,
            EndReason::Interrupted
            | EndReason::Cancelled
            | EndReason::MachineFault(_)
            | EndReason::LeaseExpired
            | EndReason::Outclaimed
            | EndReason::DeviceRemoved => Outcome::Neither,
        }
    }

    /// The reason's name; a fault of the machine goes by the fault's, so that a sessions list
    /// names it.
    pub fn name(&self) -> &'static str {
        match self {
            EndReason::MachineFault(fault) => fault.name(),
            EndReason::Submitted => "submitted",
            EndReason::Reviewed => "reviewed",
            EndReason::Released => "released",
            EndReason::Supervised => "supervised",
            EndReason::TimedOut => "timed_out",
            EndReason::Failed => "failed",
            EndReason::Cancelled => "cancelled",
            EndReason::Interrupted => "interrupted",
            EndReason::Diagnosed => "diagnosed",
            EndReason::LeaseExpired => "lease_expired",
            EndReason::Outclaimed => "outclaimed",
            EndReason::DeviceRemoved => "device_removed",
        }
    }

    /// The name for reading: words, not an identifier.
    pub fn label(&self) -> String {
        self.name().replace('_', " ")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Verdict {
    Approve,
    RequestChanges,
    Escalate,
}

/// How a session ended. If several `SessionEnded` events name a session, or its device was removed,
/// the earliest counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub reason: EndReason,
    /// The comment on the item that says why: for a stop, the blocker that keeps the item from
    /// starting again ([`State::stop_blocker`](crate::state::State::stop_blocker)).
    pub because: Option<CommentId>,
    pub(crate) stamp: Stamp,
}

impl Ended {
    pub fn at(&self) -> crate::hlc::Hlc {
        self.stamp.hlc
    }
}

/// A folded session: live from its `SessionStarted` until its `SessionEnded`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub(crate) id: SessionId,
    /// Its agent, under the key its principal has now.
    pub(crate) agent: AgentId,
    /// The key of the principal who started it, as they wrote it: what admission and removals go
    /// by, since a replacement of the key can still arrive.
    pub(crate) started_as: PrincipalKey,
    pub(crate) task: TaskId,
    pub(crate) role: SessionRole,
    pub(crate) device: DeviceKey,
    pub(crate) started: Stamp,
    pub(crate) ended: Option<Ended>,
    /// The last head the log names for the session, by its comment or its end.
    pub(crate) head: Option<NamedHead>,
    /// What the session used, by the latest count.
    pub(crate) usage: Option<Lww<Usage>>,
    /// Where the time of its turns went, by the latest count.
    pub(crate) tool_time: Option<Lww<ToolTime>>,
}

/// A head as the log names it, and when.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NamedHead {
    pub(crate) commit: CommitId,
    pub(crate) stamp: Stamp,
}

impl Session {
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Its agent, under the key its principal has now.
    pub fn agent(&self) -> &AgentId {
        &self.agent
    }

    /// Whether `agent` started it, by the key it was started as.
    pub(crate) fn is_of(&self, agent: &AgentId) -> bool {
        self.started_as == agent.principal && self.agent.name == agent.name
    }

    pub fn task(&self) -> TaskId {
        self.task
    }

    /// Who acts in the session: its agent, as this session.
    pub fn actor(&self) -> Actor {
        Actor::Agent {
            agent: self.agent.clone(),
            session: self.id,
        }
    }

    pub fn role(&self) -> SessionRole {
        self.role.clone()
    }

    /// The device the session runs on.
    pub fn device(&self) -> DeviceKey {
        self.device
    }

    pub fn started(&self) -> Stamp {
        self.started
    }

    pub fn ended(&self) -> Option<&Ended> {
        self.ended.as_ref()
    }

    /// Where the branch of a work session was when the log last named it; `None` if it never did.
    pub fn head(&self) -> Option<CommitId> {
        self.head.map(|named| named.commit)
    }

    /// When the log last named a head for the session.
    pub(crate) fn head_stamp(&self) -> Option<Stamp> {
        self.head.map(|named| named.stamp)
    }

    /// Where the head of the session stands among those of its task's other sessions: when it was
    /// named, but no later than another device took the session over.
    pub(crate) fn head_order(&self) -> Option<Stamp> {
        let named = self.head_stamp()?;
        Some(match self.ended {
            Some(ended) if self.taken_over_before(named) => ended.stamp,
            Some(_) | None => named,
        })
    }

    /// Records an end of the session, unless it ended earlier.
    pub(crate) fn end(&mut self, end: Ended) {
        if (self.ended).is_none_or(|earlier| end.stamp < earlier.stamp) {
            self.ended = Some(end);
        }
    }

    pub(crate) fn name_head(&mut self, commit: CommitId, stamp: Stamp) {
        if self.head.is_none_or(|named| named.stamp < stamp) {
            self.head = Some(NamedHead { commit, stamp });
        }
    }

    pub fn is_live(&self) -> bool {
        self.ended.is_none()
    }

    /// Whether another device had taken the session over before `stamp`: what the session wrote
    /// then, on a device that had not heard of it, does not move its task.
    pub(crate) fn taken_over_before(&self, stamp: Stamp) -> bool {
        self.ended
            .is_some_and(|ended| ended.reason == EndReason::LeaseExpired && ended.stamp < stamp)
    }

    /// Whether the session has the work on its task at `stamp`. One that ended `Outclaimed` never
    /// had it, whenever it learned so.
    pub(crate) fn holds_work_at(&self, stamp: Stamp) -> bool {
        self.role == SessionRole::Work
            && self.started < stamp
            && self
                .ended
                .is_none_or(|ended| ended.reason != EndReason::Outclaimed && ended.stamp > stamp)
    }

    /// What the session used, as the latest count of its transcript has it; `None` until its
    /// daemon counted it.
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref().map(Lww::value)
    }

    pub(crate) fn count_usage(&mut self, usage: Usage, stamp: Stamp) {
        match &mut self.usage {
            Some(existing) => {
                existing.set(usage, stamp);
            }
            None => self.usage = Some(Lww::new(usage, stamp)),
        }
    }

    /// Where the time of the session's turns went, as the latest count of its transcript has it;
    /// `None` until its daemon counted it, or while only a counting from before tool time was
    /// counted has.
    pub fn tool_time(&self) -> Option<&ToolTime> {
        self.tool_time.as_ref().map(Lww::value)
    }

    pub(crate) fn count_tool_time(&mut self, tool_time: ToolTime, stamp: Stamp) {
        match &mut self.tool_time {
            Some(existing) => {
                existing.set(tool_time, stamp);
            }
            None => self.tool_time = Some(Lww::new(tool_time, stamp)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn git_oids_round_trip_through_text_and_postcard() {
        let oid: GitOid = OID.parse().unwrap();
        assert_eq!(oid.to_string(), OID);
        assert_eq!(OID.to_uppercase().parse::<GitOid>(), Ok(oid));
        let encoded = postcard::to_stdvec(&oid).unwrap();
        assert_eq!(encoded[0], 20);
        assert_eq!(postcard::from_bytes::<GitOid>(&encoded).unwrap(), oid);
        assert_eq!(serde_json::to_string(&oid).unwrap(), format!("\"{OID}\""));
    }

    #[test]
    fn malformed_git_oids_are_refused() {
        assert_eq!("abc".parse::<GitOid>(), Err(GitOidError));
        assert_eq!(OID[..38].parse::<GitOid>(), Err(GitOidError));
        assert_eq!(
            "zz23456789abcdef0123456789abcdef01234567".parse::<GitOid>(),
            Err(GitOidError)
        );
    }
}
