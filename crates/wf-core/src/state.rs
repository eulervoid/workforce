//! The folded state of a workforce: a deterministic function of the set of accepted events.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::autonomy::Autonomy;
use crate::crdt::{Lww, Stamp};
use crate::event::{AgentDefined, DeviceProfile, Event, EventBody, EventBuilder, InviteKind};
use crate::hlc::Hlc;
use crate::hold::{Hold, HoldScope};
use crate::id::{BundleId, EventId, HashId, ItemId, SessionId, TaskId, WorkforceId};
use crate::identity::{Actor, AgentId, DeviceKey, InviteKey, PrincipalKey, Role};
use crate::item::{Bundle, Item, Task, TaskEntry};
use crate::name::{AgentName, Handle, HarnessName, Requirement};
use crate::owners::OwnerIndex;
use crate::policy::{BranchName, DEFAULT_POLICY_TOML, Policy, PolicyError, UnknownKey};
use crate::remedy::Remedy;
use crate::removal::{AppliedRemoval, Join, Judgement, Removal};
use crate::session::{AgentRoles, Session, SessionRole};
use crate::sync::{FeedVersion, Versions};
use crate::target::TargetChain;
use crate::validate::Invalid;

/// Events that wait for missing parents are capped so a malformed `deps` cannot grow memory forever.
pub const MAX_PENDING: usize = 10_000;

/// A binding can be parked while a fork takes in its history without anything vouching for its
/// key yet, so any fresh keypair can park one. Their number is capped far below `MAX_PENDING`,
/// leaving the rest of the pending events to the devices that are bound.
pub const MAX_PENDING_BINDINGS: usize = 64;

/// Bumped whenever the same log folds to another state than before: a body or a variant this
/// version learned to read, a changed rule of admission or of the fold. A state folded under
/// another version is folded again from the log.
pub const FOLD_VERSION: u32 = 13;

/// Whether an event's signatures still need checking. The store only holds verified events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    Untrusted,
    Stored,
}

/// The policy as stored, with its parsed form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyDoc {
    pub source: String,
    pub policy: Policy,
}

impl PolicyDoc {
    pub fn parse(source: &str) -> Result<Self, PolicyError> {
        Ok(Self {
            source: source.to_string(),
            policy: Policy::parse(source)?,
        })
    }
}

impl Default for PolicyDoc {
    fn default() -> Self {
        Self::parse(DEFAULT_POLICY_TOML).expect("the default policy is valid")
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub handle: Handle,
    pub role: Role,
    /// The devices bound to the member that were not removed.
    pub devices: BTreeSet<DeviceKey>,
    pub joined: Joined,
}

/// How a principal became a member.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Joined {
    /// Seeded by the genesis.
    Genesis,
    /// By the `MemberJoined` events of the principal, by their stamp, each with the invite it
    /// redeemed. One key can join more than once at the same time; the first join gives the
    /// handle, so every peer gives the member the same one.
    Invite(BTreeMap<Stamp, EventId>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub harness: HarnessName,
    pub model: Option<String>,
    pub capabilities: Vec<Requirement>,
    pub roles: AgentRoles,
    pub autonomy: Autonomy,
    pub instructions: Option<String>,
}

/// What an event did to an agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentChange<'a> {
    /// Defined it, or defined it again with what it now is.
    Defined(&'a AgentDefined),
    Removed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FeedHead {
    pub seq: u64,
    pub id: EventId,
}

/// Whether an applied event was written in this workforce or is history of the one it was forked
/// from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Own,
    History,
}

/// What the applied events say about where a new event sits in its feed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Neighbours {
    /// An applied event names the new one as its `prev`.
    pub(crate) has_child: bool,
    /// Another applied event has the same `prev`.
    pub(crate) has_sibling: bool,
}

/// What one device has written. A device that wrote two events with the same `seq` (a machine
/// restored from a snapshot, say) has several tips; both branches are kept.
///
/// Events normally arrive after their parents, but the history of a fork is applied from the
/// newest event down, so nothing here depends on the order events were applied in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Feed {
    tips: BTreeSet<FeedHead>,
    roots: u32,
    equivocated: Option<u64>,
}

impl Feed {
    pub(crate) fn new() -> Self {
        Self {
            tips: BTreeSet::new(),
            roots: 0,
            equivocated: None,
        }
    }

    /// Records an event of this feed. If another applied event already has the same `prev` (or
    /// this is a second root), two events share a `seq` and the feed has equivocated.
    pub(crate) fn record(&mut self, head: FeedHead, prev: Option<EventId>, around: Neighbours) {
        let equivocated = match prev {
            Some(prev) => {
                self.tips.remove(&FeedHead {
                    seq: head.seq - 1,
                    id: prev,
                });
                around.has_sibling
            }
            None => {
                self.roots += 1;
                self.roots > 1
            }
        };
        if equivocated {
            self.equivocated = Some(self.equivocated.map_or(head.seq, |seq| seq.min(head.seq)));
        }
        if !around.has_child {
            self.tips.insert(head);
        }
    }

    /// The highest tip: the only one unless the feed has equivocated.
    pub fn head(&self) -> FeedHead {
        *self.tips.last().expect("a feed has at least one tip")
    }

    pub fn max_seq(&self) -> u64 {
        self.head().seq
    }

    pub fn tips(&self) -> impl Iterator<Item = &FeedHead> {
        self.tips.iter()
    }

    /// The lowest `seq` at which the feed has two events, if any.
    pub fn equivocated(&self) -> Option<u64> {
        self.equivocated
    }
}

/// What is remembered about every applied event: enough to check the events that follow it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Known {
    pub(crate) hlc: Hlc,
    /// The causal parents of the event, to tell what is in the causal past of a later one.
    pub(crate) parents: Vec<EventId>,
    pub(crate) author: DeviceKey,
    pub(crate) seq: u64,
    pub(crate) origin: Origin,
    /// The latest join in its feed up to the event, itself if it is one. None for what a device
    /// writes by its binding of the genesis, and for history.
    pub(crate) written_under: Option<EventId>,
}

/// What a [`State`] needs to take in more events, and nothing else reads: every applied event, as
/// far as the check of a later one can ask about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventIndex {
    pub(crate) known: BTreeMap<EventId, Known>,
    /// Events that some applied event names as its `prev`.
    pub(crate) extended: BTreeSet<EventId>,
    /// The joins of each device in this workforce: several when it joined again, or when its feed
    /// equivocated.
    pub(crate) joins: BTreeMap<DeviceKey, BTreeMap<EventId, Join>>,
    /// Every removal of a device or a member, also one that does not count.
    pub(crate) removals: BTreeMap<EventId, AppliedRemoval>,
    /// The devices the genesis seeded, with whose they are.
    pub(crate) seeded: BTreeMap<DeviceKey, PrincipalKey>,
    pub(crate) owners: OwnerIndex,
    /// The invites that replace a principal key, with the key.
    pub(crate) replacement_invites: BTreeMap<EventId, PrincipalKey>,
}

/// A device bound to a principal: by genesis, or by redeeming an invite.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub(crate) principal: PrincipalKey,
    pub(crate) stamp: Stamp,
    /// Whether the device was bound before in its feed.
    pub(crate) again: bool,
    /// The removals of the device that it was let in again after.
    pub(crate) after: BTreeSet<EventId>,
}

impl Binding {
    /// Which of two bindings of a device is in effect, on every peer the same: the latest of those
    /// that bound it again, or else the earliest, for a device bound twice (a cloned join).
    pub(crate) fn wins_over(&self, other: &Self) -> bool {
        match (self.again, other.again) {
            (true, true) => self.stamp > other.stamp,
            (false, false) => self.stamp < other.stamp,
            (again, _) => again,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invite {
    pub kind: InviteKind,
    /// The principal that signed it: whose devices a device invite binds, or the owner who
    /// invited a new member.
    pub principal: PrincipalKey,
    pub key: InviteKey,
    pub expires_ms: u64,
    /// The device it was made on.
    pub made_on: DeviceKey,
    /// Every device whose `DeviceBound` or `MemberJoined` used this invite.
    pub redeemed_by: BTreeSet<DeviceKey>,
}

/// A fork of this workforce that an owner announced here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    pub to: WorkforceId,
    /// The members the fork keeps.
    pub members: Vec<PrincipalKey>,
    pub by: PrincipalKey,
}

/// How a forked workforce takes in the history it was forked from. Events of the parent are
/// read-only history, admitted only when named by an event already taken in, starting with the
/// heads the fork was made at. That makes them arrive newest first, so they are only recorded
/// while the history is taken in, and folded in `(hlc, id)` order once none is wanted any more.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ForkState {
    TakingIn {
        parent: WorkforceId,
        heads: Vec<EventId>,
        /// Named by an admitted event (or the fork point) but not admitted yet.
        wanted: BTreeSet<EventId>,
        admitted: BTreeMap<EventId, Event>,
    },
    Complete {
        parent: WorkforceId,
        heads: Vec<EventId>,
    },
}

impl ForkState {
    pub(crate) fn starting_at(parent: WorkforceId, heads: Vec<EventId>) -> Self {
        Self::TakingIn {
            parent,
            wanted: heads.iter().copied().collect(),
            heads,
            admitted: BTreeMap::new(),
        }
    }

    pub(crate) fn parent(&self) -> WorkforceId {
        match self {
            Self::TakingIn { parent, .. } | Self::Complete { parent, .. } => *parent,
        }
    }

    pub(crate) fn heads(&self) -> &[EventId] {
        match self {
            Self::TakingIn { heads, .. } | Self::Complete { heads, .. } => heads,
        }
    }

    /// The history that is still to be taken in.
    pub(crate) fn wanted(&self) -> Option<&BTreeSet<EventId>> {
        match self {
            Self::TakingIn { wanted, .. } => Some(wanted),
            Self::Complete { .. } => None,
        }
    }
}

/// What `wf device list` shows about a bound device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo<'a> {
    pub device: DeviceKey,
    pub principal: PrincipalKey,
    pub profile: Option<&'a DeviceProfile>,
    /// Bound with an invite that was redeemed by more than one device.
    pub invite_redeemed_twice: bool,
    /// The lowest `seq` at which the device's feed forked.
    pub equivocated: Option<u64>,
    /// Who removed it, by itself or with its member, and when.
    pub removed: Option<&'a Removal>,
}

/// What only void events created, as far as the admission of later events asks: no query shows it,
/// but what others wrote about it, not knowing it is void, is still admitted, and so is everything
/// they write afterwards.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VoidSubjects {
    pub(crate) tasks: BTreeSet<TaskId>,
    pub(crate) bundles: BTreeSet<BundleId>,
    pub(crate) sessions: BTreeMap<SessionId, Session>,
    pub(crate) agents: BTreeSet<AgentId>,
    pub(crate) invites: BTreeMap<EventId, Invite>,
    pub(crate) devices: BTreeMap<DeviceKey, Binding>,
    /// Principals by the `MemberJoined` that made them members.
    pub(crate) members: BTreeMap<PrincipalKey, BTreeSet<EventId>>,
    /// The invite that each of these `MemberJoined` redeemed.
    pub(crate) invite_of_member: BTreeMap<EventId, EventId>,
    pub(crate) holds: BTreeMap<EventId, HoldScope>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Workforce {
    pub(crate) id: WorkforceId,
    /// The name as the genesis or the latest rename set it.
    pub(crate) name: Lww<String>,
    pub(crate) founder: PrincipalKey,
    pub(crate) members: BTreeMap<PrincipalKey, Member>,
    pub(crate) devices: BTreeMap<DeviceKey, Binding>,
    pub(crate) invites: BTreeMap<EventId, Invite>,
    pub(crate) fork: Option<ForkState>,
    /// Principal keys of the parent workforce, by the key that replaced them here.
    pub(crate) aliases: BTreeMap<PrincipalKey, PrincipalKey>,
    /// The handles the history of a fork gave to principals, by their key there: those the fork
    /// leaves out are still named by them.
    pub(crate) handles_in_history: BTreeMap<PrincipalKey, Handle>,
    pub(crate) announcements: BTreeMap<EventId, Announcement>,
    pub(crate) profiles: BTreeMap<DeviceKey, Lww<DeviceProfile>>,
    /// The policy as the genesis or the latest policy event set it.
    pub(crate) policy_source: Lww<String>,
    /// The latest policy this version can read.
    pub(crate) policy: Lww<PolicyDoc>,
    /// `None` once removed, so events of its sessions stay valid in any order.
    pub(crate) agents: BTreeMap<AgentId, Lww<Option<AgentDefinition>>>,
    pub(crate) tasks: BTreeMap<TaskId, Task>,
    pub(crate) bundles: BTreeMap<BundleId, Bundle>,
    pub(crate) sessions: BTreeMap<SessionId, Session>,
    /// The ids of the sessions of each item, kept by the fold next to `sessions`.
    pub(crate) sessions_by_item: BTreeMap<TaskId, BTreeSet<SessionId>>,
    /// The chain of moves of each branch that was a target.
    pub(crate) target_chains: BTreeMap<BranchName, TargetChain>,
    /// Every hold placed, by the id of its `HoldPlaced`; lifted ones stay, so a lift is admitted
    /// in any order.
    pub(crate) holds: BTreeMap<EventId, Hold>,
    /// The holds a `HoldLifted` named.
    pub(crate) lifted_holds: BTreeSet<EventId>,
    pub(crate) void: VoidSubjects,
}

impl Workforce {
    /// The key here of a principal of the parent workforce. It does not depend on what has arrived,
    /// so admission may ask it, unlike [`State::canonical`].
    pub(crate) fn key_here(&self, principal: &PrincipalKey) -> PrincipalKey {
        self.aliases.get(principal).copied().unwrap_or(*principal)
    }

    /// The handle that whoever joins with `invite` gets. None for a device invite.
    pub(crate) fn handle_by(&self, invite: &EventId) -> Option<&Handle> {
        match &self.admitted_invite(invite)?.kind {
            InviteKind::Device => None,
            InviteKind::Member { handle } => Some(handle),
            InviteKind::Replacement { principal } => match self.members.get(principal) {
                Some(member) => Some(&member.handle),
                None => (self.admitted_joins(principal))
                    .filter_map(|join| self.void.invite_of_member.get(&join))
                    .find_map(|invite| self.handle_by(invite)),
            },
        }
    }

    /// Records `source`: the latest `stamp` wins, and only a readable policy is run.
    pub(crate) fn set_policy(&mut self, source: String, stamp: Stamp) {
        if let Ok(policy) = PolicyDoc::parse(&source) {
            self.policy.set(policy, stamp);
        }
        self.policy_source.set(source, stamp);
    }
}

/// What a pending event waits for before it can be admitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PendingOn {
    Genesis,
    /// The history of a fork, which has to be folded first.
    History,
    Event(EventId),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pending {
    pub(crate) events: BTreeMap<EventId, Event>,
    pub(crate) waiting: BTreeMap<PendingOn, BTreeSet<EventId>>,
}

impl Pending {
    pub(crate) fn insert(&mut self, waiting: PendingOn, id: EventId, event: Event) {
        self.events.insert(id, event);
        self.waiting.entry(waiting).or_default().insert(id);
    }

    pub(crate) fn release(&mut self, waiting: PendingOn) -> Vec<(EventId, Event)> {
        let Some(ids) = self.waiting.remove(&waiting) else {
            return Vec::new();
        };
        ids.iter()
            .filter_map(|id| Some((*id, self.events.remove(id)?)))
            .collect()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BuildError {
    #[error("the workforce has no genesis yet")]
    NoWorkforce,
    #[error("the history of this fork is still arriving")]
    HistoryIncomplete,
    #[error("the hybrid logical clock is used up: a past event is too far ahead for a successor")]
    ClockExhausted,
}

impl BuildError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::HistoryIncomplete => Some(Remedy::run("fetch the rest of it", "wf sync")),
            Self::NoWorkforce | Self::ClockExhausted => None,
        }
    }
}

/// What happened to the submitted event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    Applied,
    /// PendingOn for missing parents.
    Pending,
    /// Already known.
    Duplicate,
}

/// The outcome of [`State::receive`]. The store persists exactly these changes.
#[derive(Debug)]
pub struct Received {
    pub disposition: Disposition,
    /// Newly applied events in application order: the submitted one and any it released.
    pub applied: Vec<Event>,
    /// Previously pending events that turned out to be invalid and were dropped.
    pub rejected: Vec<(EventId, Invalid)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub(crate) workforce: Option<Workforce>,
    pub(crate) feeds: BTreeMap<DeviceKey, Feed>,
    pub(crate) heads: BTreeSet<EventId>,
    /// How many events have been applied.
    pub(crate) event_count: usize,
    /// The highest `hlc` of the applied events.
    pub(crate) latest_hlc: Hlc,
    /// The events of the local log that this version refuses, and why: known, so that what
    /// follows them is admitted, but not folded.
    pub(crate) refused: BTreeMap<EventId, String>,
    pub(crate) judgement: Judgement,
    /// What was void in the workforces this one was forked from, and so is no history of it.
    pub(crate) void_in_history: BTreeSet<EventId>,
    /// Not encoded with the state: it grows with every event, and one who only reads the state
    /// has no use for it. The snapshot of a replica holds it next to the state.
    #[serde(skip)]
    pub(crate) index: EventIndex,
    #[serde(skip)]
    pub(crate) pending: Pending,
    /// The workforce this state is for, until its genesis has been applied: any other genesis
    /// is refused, and so are events of another workforce.
    #[serde(skip)]
    pub(crate) expected: Option<WorkforceId>,
    /// Whether a removal or an owner change made void, or no longer void, what was folded before it.
    #[serde(skip)]
    pub(crate) outdated: bool,
}

impl State {
    /// A state that takes whichever workforce's genesis arrives first.
    pub fn new() -> Self {
        Self::default()
    }

    /// A state that only takes the genesis of workforce `id`.
    pub fn expecting(id: WorkforceId) -> Self {
        Self {
            expected: Some(id),
            ..Self::default()
        }
    }

    pub fn workforce_id(&self) -> Option<WorkforceId> {
        self.workforce.as_ref().map(|workforce| workforce.id)
    }

    /// The name in effect: of the genesis, or of the latest rename.
    pub fn name(&self) -> Option<&str> {
        self.workforce
            .as_ref()
            .map(|workforce| workforce.name.value().as_str())
    }

    pub fn founder(&self) -> Option<PrincipalKey> {
        self.workforce.as_ref().map(|workforce| workforce.founder)
    }

    pub fn policy(&self) -> Option<&PolicyDoc> {
        self.workforce
            .as_ref()
            .map(|workforce| workforce.policy.value())
    }

    /// Why this version cannot read the policy the workforce set last, if it cannot. The
    /// workforce then runs on [`State::policy`], the last one it could read, or the default.
    pub fn unreadable_policy(&self) -> Option<PolicyError> {
        let workforce = self.workforce.as_ref()?;
        let latest = workforce.policy_source.value();
        if *latest == workforce.policy.value().source {
            return None;
        }
        Policy::parse(latest).err()
    }

    /// The keys of the policy in effect that this version does not read, which a newer version
    /// may have set.
    pub fn unknown_policy_keys(&self) -> Vec<UnknownKey> {
        self.policy()
            // This version read the policy in effect, so it reads it again.
            .and_then(|policy| Policy::unknown_keys(&policy.source).ok())
            .unwrap_or_default()
    }

    /// The members, without those who were removed ([`State::former_members`]).
    pub fn members(&self) -> impl Iterator<Item = (&PrincipalKey, &Member)> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.members.iter())
            .filter(|(principal, _)| self.removal_of_member(**principal).is_none())
    }

    /// The key that whoever had `principal` has now: another when it was replaced, or is of the
    /// parent workforce.
    pub(crate) fn canonical(&self, principal: &PrincipalKey) -> PrincipalKey {
        let key =
            (self.workforce.as_ref()).map_or(*principal, |workforce| workforce.key_here(principal));
        self.judgement.successors.get(&key).copied().unwrap_or(key)
    }

    /// Looks a member up by a current key, by one that was replaced, or by a key the member used in
    /// the parent workforce.
    /// None for one who was removed.
    pub fn member(&self, principal: &PrincipalKey) -> Option<&Member> {
        self.member_or_former(principal)
            .filter(|(key, _)| self.removal_of_member(*key).is_none())
            .map(|(_, member)| member)
    }

    /// As [`State::member`], also one who was removed, with their current key.
    fn member_or_former(&self, principal: &PrincipalKey) -> Option<(PrincipalKey, &Member)> {
        let workforce = self.workforce.as_ref()?;
        let current = self.canonical(principal);
        Some((current, workforce.members.get(&current)?))
    }

    /// What `principal` may do in the workforce. None when they are not a member, and for a key that
    /// was replaced: whoever still has it may do nothing.
    pub fn role_of(&self, principal: &PrincipalKey) -> Option<Role> {
        if self.judgement.successors.contains_key(principal) {
            return None;
        }
        self.member(principal).map(|member| member.role)
    }

    /// The member a handle names, unless several members have it.
    pub fn member_by_handle(&self, handle: &str) -> Option<PrincipalKey> {
        let mut named = self
            .members()
            .filter(|(_, member)| member.handle.as_str() == handle);
        match (named.next(), named.next()) {
            (Some((principal, _)), None) => Some(*principal),
            (Some(_), Some(_)) | (None, _) => None,
        }
    }

    /// Whether another member has the handle of `principal`: a member invite that leaked was
    /// redeemed by two principals who could not see each other. A mention of the handle names
    /// neither until one of them is removed.
    pub fn shares_handle(&self, principal: &PrincipalKey) -> bool {
        let Some(member) = self.member(principal) else {
            return false;
        };
        let canonical = self.canonical(principal);
        self.members()
            .any(|(other, candidate)| *other != canonical && candidate.handle == member.handle)
    }

    /// `@ada`, also of a member who was removed and of a principal this fork left out, unless
    /// somebody else has that handle here: what one wrote must not read as the other's. The short
    /// key of any other principal.
    pub fn principal_label(&self, principal: &PrincipalKey) -> String {
        let is_of_another = |handle: &Handle, own: Option<PrincipalKey>| {
            (self.workforce.iter())
                .flat_map(|workforce| &workforce.members)
                .any(|(other, member)| Some(*other) != own && member.handle == *handle)
        };
        let handle = match self.member_or_former(principal) {
            Some((key, member)) => Some(&member.handle).filter(|handle| {
                self.removal_of_member(key).is_none() || !is_of_another(handle, Some(key))
            }),
            None => (self.workforce.as_ref())
                .and_then(|workforce| workforce.handles_in_history.get(principal))
                .filter(|handle| !is_of_another(handle, None)),
        };
        handle.map_or_else(|| principal.fmt_short(), |handle| format!("@{handle}"))
    }

    /// `@ada` for a principal, `@ada/coder/3f9a2c` for an agent in its session, and `@daemon`.
    /// Principals are named as [`State::principal_label`] does.
    pub fn actor_label(&self, actor: &Actor) -> String {
        match actor {
            Actor::Principal(key) => self.principal_label(key),
            Actor::Daemon(_) => "@daemon".to_string(),
            Actor::Agent { agent, session } => {
                format!(
                    "{}/{}/{}",
                    self.principal_label(&agent.principal),
                    agent.name,
                    session.short()
                )
            }
        }
    }

    /// The workforce this one was forked from and the heads it was forked at.
    pub fn fork_point(&self) -> Option<(WorkforceId, &[EventId])> {
        let fork = self.workforce.as_ref()?.fork.as_ref()?;
        Some((fork.parent(), fork.heads()))
    }

    /// Forks of this workforce announced by its owners.
    pub fn announcements(&self) -> impl Iterator<Item = &Announcement> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.announcements.values())
    }

    /// The principal a device is bound to.
    pub fn principal_of(&self, device: &DeviceKey) -> Option<PrincipalKey> {
        self.workforce
            .as_ref()?
            .devices
            .get(device)
            .map(|binding| binding.principal)
    }

    pub fn invite(&self, id: &EventId) -> Option<&Invite> {
        self.workforce.as_ref()?.invites.get(id)
    }

    /// Whether an invite that no device used yet is still valid at `now_ms`.
    pub fn has_open_invite(&self, now_ms: u64) -> bool {
        self.workforce.as_ref().is_some_and(|workforce| {
            workforce
                .invites
                .values()
                .any(|invite| self.is_open(invite, now_ms))
        })
    }

    /// Whether somebody can still join with `invite` at `now_ms`.
    pub(crate) fn is_open(&self, invite: &Invite, now_ms: u64) -> bool {
        invite.redeemed_by.is_empty() && invite.expires_ms > now_ms && !self.is_withdrawn(invite)
    }

    /// `laptop`: the name of a device's profile, or its short key while it has none.
    pub fn device_name(&self, device: DeviceKey) -> String {
        self.devices()
            .find(|info| info.device == device)
            .and_then(|info| info.profile.map(|profile| profile.name.clone()))
            .unwrap_or_else(|| device.fmt_short())
    }

    /// Every device that was ever bound, with what it says about itself and what is wrong with it.
    pub fn devices(&self) -> impl Iterator<Item = DeviceInfo<'_>> {
        self.workforce.iter().flat_map(|workforce| {
            workforce
                .devices
                .iter()
                .map(|(device, binding)| DeviceInfo {
                    device: *device,
                    principal: binding.principal,
                    profile: workforce.profiles.get(device).map(Lww::value),
                    invite_redeemed_twice: workforce.invites.values().any(|invite| {
                        invite.redeemed_by.len() > 1 && invite.redeemed_by.contains(device)
                    }),
                    equivocated: self.feeds.get(device).and_then(Feed::equivocated),
                    removed: self.removal_of(*device),
                })
        })
    }

    /// The agents of the members: those of one who was removed are gone with them.
    pub fn agents(&self) -> impl Iterator<Item = (&AgentId, &AgentDefinition)> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.agents.iter())
            .filter(|(id, _)| self.removal_of_member(id.principal).is_none())
            .filter_map(|(id, definition)| Some((id, definition.value().as_ref()?)))
    }

    /// The agents of the key that `invite` replaces which `successor`, who joined with it, has not
    /// defined yet. None for an invite that replaces no key.
    pub fn agents_to_take_over(
        &self,
        invite: EventId,
        successor: PrincipalKey,
    ) -> Vec<AgentDefined> {
        let Some(workforce) = &self.workforce else {
            return Vec::new();
        };
        let Some(InviteKind::Replacement {
            principal: replaced,
        }) = workforce.invites.get(&invite).map(|invite| &invite.kind)
        else {
            return Vec::new();
        };
        let has_defined = |name: &AgentName| {
            workforce.agents.contains_key(&AgentId {
                principal: successor,
                name: name.clone(),
            })
        };
        (workforce.agents.iter())
            .filter(|(id, _)| id.principal == *replaced && !has_defined(&id.name))
            .filter_map(|(id, definition)| {
                let AgentDefinition {
                    harness,
                    model,
                    capabilities,
                    roles,
                    autonomy,
                    instructions,
                } = definition.value().clone()?;
                Some(AgentDefined {
                    name: id.name.clone(),
                    harness,
                    model,
                    capabilities,
                    roles,
                    autonomy,
                    instructions,
                })
            })
            .collect()
    }

    /// What `event` did to `agent`: defined or removed it. `None` for any other event.
    pub fn agent_change<'a>(&self, agent: &AgentId, event: &'a Event) -> Option<AgentChange<'a>> {
        if !self.counts(event) {
            return None;
        }
        let (name, change) = if let EventBody::AgentDefined(defined) = &event.content.body {
            (&defined.name, AgentChange::Defined(defined))
        } else if let EventBody::AgentRemoved(removed) = &event.content.body {
            (&removed.name, AgentChange::Removed)
        } else {
            return None;
        };
        let principal = self.canonical(&event.content.actor.principal());
        (*name == agent.name && principal == agent.principal).then_some(change)
    }

    /// What `events` did to `agent`, in the order they fold: each definition and removal, with
    /// its event.
    pub fn agent_history<'a>(
        &self,
        agent: &AgentId,
        events: &'a [Event],
    ) -> Vec<(&'a Event, AgentChange<'a>)> {
        let mut history: Vec<(&Event, AgentChange)> = events
            .iter()
            .filter_map(|event| Some((event, self.agent_change(agent, event)?)))
            .collect();
        history.sort_by_cached_key(|(event, _)| (event.content.hlc, event.id()));
        history
    }

    /// An agent of a member, as [`State::agents`] has it.
    pub fn agent(&self, name: &AgentName, principal: PrincipalKey) -> Option<&AgentDefinition> {
        if self.removal_of_member(principal).is_some() {
            return None;
        }
        let id = AgentId {
            principal,
            name: name.clone(),
        };
        self.workforce.as_ref()?.agents.get(&id)?.value().as_ref()
    }

    pub fn session(&self, id: SessionId) -> Option<&Session> {
        self.workforce.as_ref()?.sessions.get(&id)
    }

    /// All sessions, live or ended, ordered by id.
    pub fn sessions(&self) -> impl Iterator<Item = &Session> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.sessions.values())
    }

    /// The sessions of one item, live or ended, ordered by id.
    pub fn sessions_of(&self, item: TaskId) -> impl Iterator<Item = &Session> {
        self.workforce.iter().flat_map(move |workforce| {
            workforce
                .sessions_by_item
                .get(&item)
                .into_iter()
                .flatten()
                .filter_map(|id| workforce.sessions.get(id))
        })
    }

    pub fn live_sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions().filter(|session| session.is_live())
    }

    /// The work session of an item that named a head last, by when it did. One that was taken over
    /// counts as of then, though its device names its head only once it comes back: what the
    /// sessions after it named is later work.
    pub(crate) fn latest_head_session(&self, item: TaskId) -> Option<&Session> {
        self.sessions_of(item)
            .filter(|session| session.role() == SessionRole::Work)
            .filter(|session| session.head().is_some())
            .max_by_key(|session| session.head_order())
    }

    /// Where the work on an item is, as the log last named it: the latest head any of its work
    /// sessions named, whether or not that session holds the claim.
    pub fn work_head(&self, item: TaskId) -> Option<crate::session::CommitId> {
        self.latest_head_session(item).and_then(Session::head)
    }

    /// The snapshot of the work that `comment` on `item` shows: the one its writer took at it when
    /// a work session on the item wrote it, else the one a work session on the item parked on with
    /// a blocker the comment resolves (the latest such blocker). `None` for any other comment.
    pub fn comment_snapshot(
        &self,
        item: TaskId,
        comment: crate::id::CommentId,
    ) -> Option<crate::session::CommentSnapshot> {
        use crate::event::CommentKind;
        use crate::session::CommentSnapshot;

        let comments = self.task_including_archived(item)?.item().comments();
        let works_on_item = |session: SessionId| {
            self.session(session).is_some_and(|session| {
                session.role() == SessionRole::Work && session.task() == item
            })
        };
        if let Some(session) = comments.get(&comment)?.session()
            && works_on_item(session)
        {
            return Some(CommentSnapshot::Taken { session, comment });
        }
        comments
            .iter()
            .filter(|(_, blocker)| blocker.kind == CommentKind::Blocker)
            .filter(|(_, blocker)| {
                blocker
                    .resolved()
                    .is_some_and(|resolved| resolved.by == comment)
            })
            .filter_map(|(id, blocker)| Some((*id, blocker, blocker.session()?)))
            .filter(|(_, _, session)| works_on_item(*session))
            .max_by_key(|(id, blocker, _)| (blocker.at, *id))
            .map(|(blocker, _, session)| CommentSnapshot::Parked { session, blocker })
    }

    pub fn task(&self, id: TaskId) -> Option<TaskEntry<'_>> {
        self.workforce.as_ref()?.tasks.get(&id).map(TaskEntry::of)
    }

    /// All tasks, archived ones as stubs, ordered by id.
    pub fn tasks(&self) -> impl Iterator<Item = TaskEntry<'_>> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.tasks.values())
            .map(TaskEntry::of)
    }

    pub fn live_tasks(&self) -> impl Iterator<Item = &Task> {
        self.tasks().filter_map(|entry| match entry {
            TaskEntry::Live(task) => Some(task),
            TaskEntry::Archived(_) => None,
        })
    }

    /// A task with all its data, also when it is archived and [`State::task`] shows a stub: for
    /// what shows one task in full, and for facts that archiving does not change.
    pub fn task_including_archived(&self, id: TaskId) -> Option<&Task> {
        self.workforce.as_ref()?.tasks.get(&id)
    }

    /// The task an item id names, if the item is a task: where only a task will do, the id is
    /// checked once here.
    pub fn task_id(&self, item: ItemId) -> Option<TaskId> {
        let task = TaskId::from_bytes(*item.as_bytes());
        self.workforce
            .as_ref()?
            .tasks
            .contains_key(&task)
            .then_some(task)
    }

    /// The bundle an item id names, if the item is a bundle, checked once as
    /// [`State::task_id`] checks a task.
    pub fn bundle_id(&self, item: ItemId) -> Option<BundleId> {
        let bundle = BundleId::from_bytes(*item.as_bytes());
        self.workforce
            .as_ref()?
            .bundles
            .contains_key(&bundle)
            .then_some(bundle)
    }

    /// A bundle, also when it is archived.
    pub fn bundle(&self, id: BundleId) -> Option<&Bundle> {
        self.workforce.as_ref()?.bundles.get(&id)
    }

    /// Every bundle, the archived ones too, ordered by id.
    pub fn bundles(&self) -> impl Iterator<Item = &Bundle> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.bundles.values())
    }

    /// The bundles that are not archived.
    pub fn live_bundles(&self) -> impl Iterator<Item = &Bundle> {
        self.bundles()
            .filter(|bundle| bundle.item().archived_at().is_none())
    }

    /// The tasks in `bundle`, archived ones too, ordered by id.
    pub fn bundle_members(&self, bundle: BundleId) -> impl Iterator<Item = &Task> {
        self.tasks_including_archived()
            .filter(move |task| task.bundle() == Some(bundle))
    }

    /// The bundle `task` is in, if it is in one that exists.
    pub fn bundle_of(&self, task: &Task) -> Option<&Bundle> {
        self.bundle(task.bundle()?)
    }

    /// The item with this id, whatever its kind, also when it is archived.
    pub fn item(&self, id: ItemId) -> Option<&Item> {
        match self.task_id(id) {
            Some(task) => self.task_including_archived(task).map(Task::item),
            None => self.bundle(self.bundle_id(id)?).map(Bundle::item),
        }
    }

    /// Every item, whatever its kind, also the archived ones.
    pub fn items(&self) -> impl Iterator<Item = &Item> {
        self.tasks_including_archived()
            .map(Task::item)
            .chain(self.bundles().map(Bundle::item))
    }

    /// Every item that is not archived, whatever its kind.
    pub fn live_items(&self) -> impl Iterator<Item = &Item> {
        self.items().filter(|item| item.archived_at().is_none())
    }

    pub(crate) fn tasks_including_archived(&self) -> impl Iterator<Item = &Task> {
        self.workforce
            .iter()
            .flat_map(|workforce| workforce.tasks.values())
    }

    pub fn feeds(&self) -> &BTreeMap<DeviceKey, Feed> {
        &self.feeds
    }

    /// What is known of each author's feed: what a peer needs to know to send the rest.
    pub fn versions(&self) -> Versions {
        self.feeds
            .iter()
            .map(|(author, feed)| {
                (
                    *author,
                    FeedVersion {
                        max_seq: feed.max_seq(),
                        tips: feed.tips().copied().collect(),
                    },
                )
            })
            .collect()
    }

    /// Devices whose feed has two events with the same `seq`, and the lowest such `seq`.
    pub fn equivocations(&self) -> impl Iterator<Item = (DeviceKey, u64)> + '_ {
        self.feeds
            .iter()
            .filter_map(|(author, feed)| Some((*author, feed.equivocated()?)))
    }

    /// The events of the local log that an earlier version admitted and this one refuses, each
    /// with the reason. They are kept and sent to peers, and nothing they say is in the state.
    pub fn refused_events(&self) -> impl Iterator<Item = (EventId, &str)> {
        self.refused
            .iter()
            .map(|(id, reason)| (*id, reason.as_str()))
    }

    /// Events nothing else depends on yet.
    pub fn heads(&self) -> &BTreeSet<EventId> {
        &self.heads
    }

    pub fn event_count(&self) -> usize {
        self.event_count
    }

    /// What this state needs to take in more events; its encoding leaves it out.
    pub fn index(&self) -> &EventIndex {
        &self.index
    }

    /// Gives a decoded state its index back, so that it takes in events again. `None` when
    /// `index` is not of as many events as the state.
    pub fn with_index(self, index: EventIndex) -> Option<Self> {
        (index.known.len() == self.event_count).then_some(Self { index, ..self })
    }

    /// Whether the event has been applied. Asks the index, which a state read from the daemon
    /// does not have.
    pub fn contains(&self, id: &EventId) -> bool {
        self.index.known.contains_key(id)
    }

    /// Whether the event was written in this workforce, if it has been applied. Asks the index,
    /// like [`State::contains`].
    pub fn origin_of(&self, id: &EventId) -> Option<Origin> {
        self.index.known.get(id).map(|known| known.origin)
    }

    pub fn pending_events(&self) -> impl Iterator<Item = &Event> {
        self.pending.events.values()
    }

    /// The events of the parent workforce that a fork has been told about (by the fork point or
    /// by history already taken in) but does not have yet.
    pub fn wanted_history(&self) -> BTreeSet<EventId> {
        self.workforce
            .as_ref()
            .and_then(|workforce| workforce.fork.as_ref())
            .and_then(ForkState::wanted)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether this is a fork that is still taking in the history it was made from. Nothing can
    /// be written until it has.
    pub fn history_incomplete(&self) -> bool {
        self.workforce
            .as_ref()
            .and_then(|workforce| workforce.fork.as_ref())
            .is_some_and(|fork| fork.wanted().is_some())
    }

    /// Starts the genesis of a fork of this workforce: it continues the feed `author` has here
    /// and comes after everything this state has seen.
    pub fn fork_genesis_builder(
        &self,
        author: DeviceKey,
        actor: Actor,
        now_ms: u64,
    ) -> Result<EventBuilder, BuildError> {
        let mut builder = self.builder(author, actor, now_ms)?;
        builder.workforce = None;
        builder.deps = Vec::new();
        Ok(builder)
    }

    /// The `hlc` of the next event written on this state at `now_ms`, for a statement that has to
    /// name it before the event is built.
    pub fn next_hlc(&self, now_ms: u64) -> Result<Hlc, BuildError> {
        Hlc::next_after(self.latest_hlc, now_ms).ok_or(BuildError::ClockExhausted)
    }

    /// Starts an event authored by `author` on top of everything this state has seen.
    pub fn builder(
        &self,
        author: DeviceKey,
        actor: Actor,
        now_ms: u64,
    ) -> Result<EventBuilder, BuildError> {
        let workforce = self.workforce.as_ref().ok_or(BuildError::NoWorkforce)?;
        if self.history_incomplete() {
            return Err(BuildError::HistoryIncomplete);
        }
        let head = self.feeds.get(&author).map(Feed::head);
        Ok(EventBuilder {
            workforce: Some(workforce.id),
            author,
            actor,
            seq: head.map_or(1, |head| head.seq + 1),
            prev: head.map(|head| head.id),
            deps: self.heads.iter().copied().collect(),
            hlc: self.next_hlc(now_ms)?,
        })
    }
}
