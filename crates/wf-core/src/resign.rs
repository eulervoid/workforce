//! Signing a log of event version 2 to 6 again in the current version: `wf import --resign`.
//!
//! It reads the `content` of each line of a `wf export` by version 2 to 6, as that version
//! showed it, not the signed bytes, so no decoder of an older version is kept. Up to version 6
//! a task had no target of its own, and a merge or a move of the target did not name its branch:
//! it gets the target of the policy in force when it was written. Up to version 5, in addition,
//! there were lanes: an agent gets the roles its lanes stood for, and tasks and the policy lose
//! theirs. In version 4, in addition, a task was created in no bundle and without dependencies,
//! which events of their own gave it right after. In version 3, in addition, an agent's autonomy had
//! no `background_limit`, which is then the default. The whole log becomes one feed of this device
//! under a new genesis: every id changes, and every id an event names, or a text refers to, is
//! changed with it. A session that has not ended ends `Interrupted` after the last event, as the
//! daemon ends one it cannot resume: nothing runs it in the new workforce. Version 2 had types of
//! items: every item becomes a task with its fields and state, a `supersedes` link is dropped, and
//! the policy's `[types]` become `[tasks]`. Before the result is handed out, the export and the new
//! log, both read without lanes, fold to the same agents and items under the map of ids, but for
//! what the ends of those sessions change.
//! Delete this module, with `wf import --resign`, once no log of version 2 to 6 is left (SPEC §6,
//! §17.7).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Debug, Display};

use serde::Deserialize;
use serde_json::Value;

use crate::autonomy::Autonomy;
use crate::body::{Body, StepId};
use crate::crdt::SetChange;
use crate::event::{
    AgentDefined, BundleChange, Change, EVENT_VERSION, Event, EventBody, EventBuilder,
    EventContent, EventError, Genesis, ItemRef, SessionEnded, TaskCreated, TaskEdited, TaskLinked,
    TaskMoved,
};
use crate::hlc::Hlc;
use crate::id::{
    BundleId, CommentId, EventId, HashId, ItemId, PrefixIndex, SHORT_COMMENT_ID_LEN, SHORT_ID_LEN,
    SessionId, TaskId, WorkforceId,
};
use crate::identity::{
    Actor, AgentId, DeviceKey, DeviceSigner, MemberSeed, PrincipalKey, PrincipalSigner, Signed,
};
use crate::item::{Item, Priority, TaskState};
use crate::lifecycle::{AfterEnd, Closing, Interruption, SessionEnd};
use crate::name::{AgentName, HarnessName, Label, RecoveryLevelName, Requirement, ReviewLevelName};
use crate::policy::{BranchName, MergeConfig, Policy, PolicyError, RecoveryStep};
use crate::refs::{self, Token};
use crate::remedy::{Remedy, Step};
use crate::session::{AgentRole, AgentRoles, CommitId, EndReason, SessionRole};
use crate::state::{BuildError, Disposition, Origin, State, Trust};
use crate::validate::Invalid;

/// The event version that had types of items.
const TYPED_VERSION: u16 = 2;

/// The last event version that had lanes.
const LAST_LANED_VERSION: u16 = 5;

/// The event versions whose exports this module reads.
pub const OLD_VERSIONS: [u16; 5] = [TYPED_VERSION, 3, 4, LAST_LANED_VERSION, 6];

/// The lane whose agents answered blockers. It held no tasks.
const SUPERVISION_LANE: &str = "supervision";

/// The lane tasks went to when neither they nor the policy named one.
const DEFAULT_LANE: &str = "default";

#[derive(Debug, thiserror::Error)]
pub enum ResignError {
    #[error("event {id}: {message}")]
    Unreadable { id: EventId, message: String },
    #[error("event {id} is of version {version}; this reads exports of versions 2 to 6")]
    Version { id: EventId, version: u16 },
    #[error("event {id} is a `{kind}`, which version {version} did not write")]
    UnknownKind {
        id: EventId,
        kind: String,
        version: u16,
    },
    #[error("the export holds no genesis, so not a whole workforce")]
    NoGenesis,
    #[error("the export holds the geneses of {0} workforces that are not forks of one another")]
    SeveralWorkforces(usize),
    #[error("the principal key of this device for workforce {0} is not the key of its founder")]
    NotFounder(WorkforceId),
    #[error(
        "event {id} is by another principal than the founder, {principal}: only the log of a \
         workforce of one principal can be signed again"
    )]
    OtherPrincipal {
        id: EventId,
        principal: PrincipalKey,
    },
    #[error(
        "sessions of other devices have not ended: {}; their daemons may still run them",
        .0.join(", ")
    )]
    SessionsElsewhere(Vec<String>),
    #[error("the policy does not read in the current form")]
    Policy(#[source] PolicyError),
    #[error("event {id}, a `{kind}`, is refused once signed again")]
    Refused {
        id: EventId,
        kind: &'static str,
        #[source]
        invalid: Invalid,
    },
    #[error("event {id}, a `{kind}`, waits for an event the new log lacks")]
    Waits { id: EventId, kind: &'static str },
    #[error("the new log does not fold to what the export does: {0}")]
    Mismatch(String),
    #[error("ending the sessions that were open")]
    Build(#[from] BuildError),
    #[error(transparent)]
    Sign(#[from] EventError),
    #[error(transparent)]
    Key(#[from] crate::identity::KeyError),
}

impl ResignError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        let to = "sign it again";
        let export = || {
            Step::run(
                "export again with the wf that wrote the export",
                "wf export > old.jsonl",
            )
        };
        match self {
            Self::SessionsElsewhere(_) => Some(Remedy::in_order(
                to,
                [
                    Step::run("stop the daemon on each of those devices", "wf daemon stop"),
                    export(),
                    Step::run(
                        "import it, which ends these sessions; commits that are only on those \
                         devices stay there",
                        "wf import --resign --other-devices-stopped old.jsonl",
                    ),
                ],
            )),
            Self::Build(error) => error.remedy(),
            Self::Policy(_) => Some(Remedy::in_order(
                to,
                [
                    Step::run(
                        "rewrite the policy with the wf that wrote the export",
                        "wf policy edit",
                    ),
                    export(),
                ],
            )),
            Self::Unreadable { .. }
            | Self::Version { .. }
            | Self::UnknownKind { .. }
            | Self::NoGenesis
            | Self::SeveralWorkforces(_)
            | Self::NotFounder(_)
            | Self::OtherPrincipal { .. }
            | Self::Refused { .. }
            | Self::Waits { .. }
            | Self::Mismatch(_)
            | Self::Sign(_)
            | Self::Key(_) => None,
        }
    }
}

/// One line of `wf export` by version 2 to 6. Its `event`, the signed bytes, is not read.
#[derive(Deserialize)]
pub struct ExportedEvent {
    id: EventId,
    kind: String,
    content: Value,
}

/// A session of the export that has not ended, by its old ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSession {
    pub id: SessionId,
    pub task: TaskId,
    pub role: SessionRole,
    /// The device it runs on.
    pub device: DeviceKey,
}

/// Whether the daemons of the principal's other devices may still run sessions of the old
/// workforce, which only the principal knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OtherDevices {
    /// A session of another device that has not ended is refused.
    MayRun,
    /// It ends as those of this device do.
    Stopped,
}

/// How the sessions that have not ended are ended.
pub struct EndSessions {
    pub now_ms: u64,
    pub other_devices: OtherDevices,
    /// Where the branch of the task of a work session was, by the old id of the session. One
    /// without work of its own, or whose branch is not on this device, is left out.
    pub heads: BTreeMap<SessionId, CommitId>,
}

/// A session that was open in the export and ends in the new log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndedSession {
    pub old: SessionId,
    pub new: SessionId,
    /// The new id of its task.
    pub task: TaskId,
    /// The head its end names.
    pub head: Option<CommitId>,
}

/// A task that was in another lane than the policy's for tasks, so other agents may take it now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanedTask {
    /// Its new id.
    pub task: TaskId,
    pub lane: String,
}

/// The log signed again.
pub struct Resigned {
    pub old_workforce: WorkforceId,
    pub workforce: WorkforceId,
    /// The genesis, then every event carried over, then the ends of the sessions that were open,
    /// in the order they were signed.
    pub events: Vec<Event>,
    /// The new id of every event carried over, by its old one, with the kind of its body.
    pub renamed: BTreeMap<EventId, (EventId, &'static str)>,
    /// How many events of each kind were not carried over.
    pub dropped: BTreeMap<String, usize>,
    /// The sessions that were open, in the order they started.
    pub ended: Vec<EndedSession>,
    /// The tasks whose lane was not the one of the policy's `[tasks]`.
    pub laned: Vec<LanedTask>,
}

impl Resigned {
    pub fn item(&self, old: TaskId) -> Option<TaskId> {
        renamed(&self.renamed, old)
    }

    pub fn session(&self, old: SessionId) -> Option<SessionId> {
        renamed(&self.renamed, old)
    }

    pub fn comment(&self, old: CommentId) -> Option<CommentId> {
        renamed(&self.renamed, old)
    }

    pub fn event(&self, old: EventId) -> Option<EventId> {
        renamed(&self.renamed, old)
    }

    /// Every task, by its old id and its new one.
    pub fn tasks(&self) -> impl Iterator<Item = (TaskId, TaskId)> + '_ {
        self.of_kind("TaskCreated")
    }

    /// Every session, by its old id and its new one.
    pub fn sessions(&self) -> impl Iterator<Item = (SessionId, SessionId)> + '_ {
        self.of_kind("SessionStarted")
    }

    fn of_kind<T: From<EventId>>(&self, kind: &'static str) -> impl Iterator<Item = (T, T)> + '_ {
        self.renamed
            .iter()
            .filter(move |(_, (_, renamed_kind))| *renamed_kind == kind)
            .map(|(old, (new, _))| (T::from(*old), T::from(*new)))
    }
}

fn renamed<T: HashId + From<EventId>>(
    map: &BTreeMap<EventId, (EventId, &'static str)>,
    old: T,
) -> Option<T> {
    map.get(&event_id(old)).map(|(new, _)| T::from(*new))
}

fn event_id(id: impl HashId) -> EventId {
    EventId::from_bytes(*id.as_bytes())
}

/// The envelope as versions 2 to 6 showed it. `seq` and `prev` are made again.
#[derive(Deserialize)]
struct Content {
    v: u16,
    workforce: Option<WorkforceId>,
    author: DeviceKey,
    actor: Actor,
    deps: Vec<EventId>,
    hlc: Hlc,
    body: Value,
}

#[derive(Deserialize)]
struct Statement<T> {
    statement: T,
}

#[derive(Deserialize)]
struct PolicyStatement {
    policy: String,
}

#[derive(Deserialize)]
struct RenameStatement {
    name: String,
}

/// `TaskCreated` as versions 2 to 6 showed it, without a target. Up to version 5 it had a lane,
/// which reads as none in version 6. Up to version 4 it named no bundle and
/// no dependencies; version 2 had no recovery level, and the type of the item, which is left out.
#[derive(Deserialize)]
struct OldTaskCreated {
    title: String,
    body: String,
    priority: Option<Priority>,
    lane: Option<String>,
    labels: Vec<Label>,
    requires: Vec<Requirement>,
    review: Option<ReviewLevelName>,
    recovery: Option<RecoveryLevelName>,
    bundle: Option<BundleId>,
    #[serde(default)]
    depends_on: Vec<TaskId>,
    state: TaskState,
}

/// `TaskEdited` as versions 2 to 6 showed it: each change is one of the current version or, up to
/// version 5, `Lane`.
#[derive(Deserialize)]
struct OldTaskEdited {
    task: TaskId,
    changes: Vec<Value>,
}

/// `AgentDefined` as versions 2 to 5 showed it, with lanes in place of roles.
#[derive(Deserialize)]
struct OldAgentDefined {
    name: AgentName,
    harness: HarnessName,
    model: Option<String>,
    capabilities: Vec<Requirement>,
    lanes: Vec<String>,
    autonomy: Autonomy,
    instructions: Option<String>,
}

/// The roles an agent in `lanes` had: the `supervision` lane answered blockers, any other gave
/// work, and an agent was offered reviews and diagnoses whatever its lanes. One in `supervision`
/// alone was meant to supervise and nothing else.
fn roles_of_lanes(lanes: &[String]) -> AgentRoles {
    let supervises = lanes.iter().any(|lane| lane == SUPERVISION_LANE);
    let works = lanes.iter().any(|lane| lane != SUPERVISION_LANE);
    match (works, supervises) {
        (true, true) => [
            AgentRole::Work,
            AgentRole::Review,
            AgentRole::Supervise,
            AgentRole::Diagnose,
        ]
        .into(),
        (true, false) => [AgentRole::Work, AgentRole::Review, AgentRole::Diagnose].into(),
        (false, true) => [AgentRole::Supervise].into(),
        (false, false) => [AgentRole::Review, AgentRole::Diagnose].into(),
    }
}

/// `TaskLinked` as version 2 showed it, with a link that was a dependency or a `supersedes`.
#[derive(Deserialize)]
struct OldItemLinked {
    item: TaskId,
    link: OldLink,
}

#[derive(Deserialize)]
enum OldLink {
    DependsOn(SetChange<TaskId>),
    Supersedes(#[expect(dead_code, reason = "the link is dropped")] TaskId),
}

enum OldBody {
    Genesis(Genesis),
    Policy(String),
    /// The workforce was given this name.
    Renamed(String),
    /// An invite, a bind, a join, a fork announcement, a `supersedes` link or an edit of nothing
    /// but a lane: nothing of it is carried over.
    Dropped,
    Carried(EventBody),
}

struct OldEvent {
    id: EventId,
    kind: String,
    workforce: Option<WorkforceId>,
    author: DeviceKey,
    actor: Actor,
    deps: Vec<EventId>,
    hlc: Hlc,
    body: OldBody,
    /// The lane it put a task in, if it did.
    lane: Option<LaneSet>,
}

/// An event put `task` in `lane`, or with `None` back in the policy's for tasks.
struct LaneSet {
    task: TaskId,
    lane: Option<String>,
}

/// Version 2 named the task of a move, an edit, a session, a review, a merge, a merge claim and a
/// run of the checks `item`; the current version names it `task`.
fn item_named_task(mut body: Value) -> Value {
    if let Some(fields) = body.as_object_mut()
        && let Some(task) = fields.remove("item")
    {
        fields.insert("task".to_string(), task);
    }
    body
}

/// The targets the policies of an export named, by workforce, each from when its policy was set.
/// An export of a fork holds the policies of its parents too.
struct PolicyTargets(BTreeMap<WorkforceId, BTreeMap<(Hlc, EventId), BranchName>>);

impl PolicyTargets {
    /// Leaves out what does not read: reading the events says why.
    fn read(exported: &[ExportedEvent]) -> Self {
        let mut targets: BTreeMap<WorkforceId, BTreeMap<_, _>> = BTreeMap::new();
        for event in exported {
            if !matches!(event.kind.as_str(), "Genesis" | "PolicySet") {
                continue;
            }
            let Ok(content) = Content::deserialize(&event.content) else {
                continue;
            };
            let Ok(signed) = Statement::<PolicyStatement>::deserialize(&content.body) else {
                continue;
            };
            if let Some(target) = merge_target(&signed.statement.policy) {
                targets
                    .entry(content.workforce.unwrap_or(event.id.into()))
                    .or_default()
                    .insert((content.hlc, event.id), target);
            }
        }
        Self(targets)
    }

    /// The target of the policy `workforce` ran on at `stamp`: the latest one before it.
    fn in_force(&self, workforce: Option<WorkforceId>, stamp: (Hlc, EventId)) -> BranchName {
        workforce
            .and_then(|workforce| self.0.get(&workforce))
            .and_then(|targets| targets.range(..stamp).next_back())
            .map_or_else(
                || MergeConfig::default().target,
                |(_, target)| target.clone(),
            )
    }
}

/// The `[merge] target` of a policy of any version. `None` for a policy no version could run on.
fn merge_target(policy: &str) -> Option<BranchName> {
    let policy: toml::Table = policy.parse().ok()?;
    match policy.get("merge").and_then(|merge| merge.get("target")) {
        Some(target) => BranchName::new(target.as_str()?).ok(),
        None => Some(MergeConfig::default().target),
    }
}

impl OldEvent {
    fn read(exported: ExportedEvent, targets: &PolicyTargets) -> Result<Self, ResignError> {
        let id = exported.id;
        let unreadable = |error: serde_json::Error| ResignError::Unreadable {
            id,
            message: error.to_string(),
        };
        let content: Content = serde_json::from_value(exported.content).map_err(unreadable)?;
        if !OLD_VERSIONS.contains(&content.v) {
            return Err(ResignError::Version {
                id,
                version: content.v,
            });
        }
        let mut kind = exported.kind;
        let typed = content.v == TYPED_VERSION;
        let mut value = match kind.as_str() {
            "ItemMoved" | "ItemEdited" | "SessionStarted" | "CheckRun" | "Reviewed" | "Merged"
            | "MergeClaimed"
                if typed =>
            {
                item_named_task(content.body)
            }
            _ => content.body,
        };
        if let ("Merged" | "TargetMoved", Some(fields)) = (kind.as_str(), value.as_object_mut()) {
            let target = targets.in_force(content.workforce, (content.hlc, id));
            fields.insert("target".to_string(), target.as_str().into());
        }
        let carried = |body: Result<EventBody, serde_json::Error>| {
            body.map(OldBody::Carried).map_err(unreadable)
        };
        let mut lane = None;
        use serde_json::from_value;
        let body = match (kind.as_str(), typed) {
            ("Genesis", _) => OldBody::Genesis(
                from_value::<Statement<Genesis>>(value)
                    .map_err(unreadable)?
                    .statement,
            ),
            ("PolicySet", _) => OldBody::Policy(
                from_value::<Statement<PolicyStatement>>(value)
                    .map_err(unreadable)?
                    .statement
                    .policy,
            ),
            ("WorkforceRenamed", _) => OldBody::Renamed(
                from_value::<Statement<RenameStatement>>(value)
                    .map_err(unreadable)?
                    .statement
                    .name,
            ),
            ("InviteCreated" | "DeviceBound" | "MemberJoined" | "ForkAnnounced", _) => {
                OldBody::Dropped
            }
            ("ItemCreated", true) | ("TaskCreated", false) => {
                let created: OldTaskCreated = from_value(value).map_err(unreadable)?;
                lane = Some(LaneSet {
                    task: id.into(),
                    lane: created.lane,
                });
                OldBody::Carried(EventBody::TaskCreated(TaskCreated {
                    title: created.title,
                    body: created.body,
                    priority: created.priority,
                    labels: created.labels,
                    requires: created.requires,
                    review: created.review,
                    recovery: created.recovery,
                    bundle: created.bundle,
                    depends_on: created.depends_on,
                    target: None,
                    state: created.state,
                }))
            }
            ("ItemLinked", true) => {
                let linked: OldItemLinked = from_value(value).map_err(unreadable)?;
                match linked.link {
                    OldLink::DependsOn(depends_on) => {
                        OldBody::Carried(EventBody::TaskLinked(TaskLinked {
                            task: linked.item,
                            depends_on,
                        }))
                    }
                    OldLink::Supersedes(_) => {
                        kind = "ItemLinked (supersedes)".to_string();
                        OldBody::Dropped
                    }
                }
            }
            ("ItemMoved", true) => carried(from_value(value).map(EventBody::TaskMoved))?,
            ("ItemEdited", true) | ("TaskEdited", false) => {
                let edited: OldTaskEdited = from_value(value).map_err(unreadable)?;
                let mut changes = Vec::new();
                for change in edited.changes {
                    match change.get("Lane") {
                        Some(set) => {
                            lane = Some(LaneSet {
                                task: edited.task,
                                lane: from_value(set.clone()).map_err(unreadable)?,
                            });
                        }
                        None => changes.push(from_value::<Change>(change).map_err(unreadable)?),
                    }
                }
                if changes.is_empty() && lane.is_some() {
                    kind = format!("{kind} (lane)");
                    OldBody::Dropped
                } else {
                    OldBody::Carried(EventBody::TaskEdited(TaskEdited {
                        task: edited.task,
                        changes,
                    }))
                }
            }
            ("TaskLinked", false) => carried(from_value(value).map(EventBody::TaskLinked))?,
            ("TaskMoved", false) => carried(from_value(value).map(EventBody::TaskMoved))?,
            ("BundleCreated", false) => carried(from_value(value).map(EventBody::BundleCreated))?,
            ("BundleEdited", false) => carried(from_value(value).map(EventBody::BundleEdited))?,
            ("BundleMoved", false) => carried(from_value(value).map(EventBody::BundleMoved))?,
            ("AgentDefined", _) if content.v > LAST_LANED_VERSION => {
                carried(from_value(value).map(EventBody::AgentDefined))?
            }
            ("AgentDefined", _) => {
                let defined: OldAgentDefined = from_value(value).map_err(unreadable)?;
                OldBody::Carried(EventBody::AgentDefined(AgentDefined {
                    roles: roles_of_lanes(&defined.lanes),
                    name: defined.name,
                    harness: defined.harness,
                    model: defined.model,
                    capabilities: defined.capabilities,
                    autonomy: defined.autonomy,
                    instructions: defined.instructions,
                }))
            }
            ("AgentRemoved", _) => carried(from_value(value).map(EventBody::AgentRemoved))?,
            ("DeviceProfile", _) => carried(from_value(value).map(EventBody::DeviceProfile))?,
            ("ItemArchived", _) => carried(from_value(value).map(EventBody::ItemArchived))?,
            ("ItemUnarchived", _) => carried(from_value(value).map(EventBody::ItemUnarchived))?,
            ("Commented", _) => carried(from_value(value).map(EventBody::Commented))?,
            ("SessionStarted", _) => carried(from_value(value).map(EventBody::SessionStarted))?,
            ("SessionEnded", _) => carried(from_value(value).map(EventBody::SessionEnded))?,
            ("SessionUsage", _) => carried(from_value(value).map(EventBody::SessionUsage))?,
            ("SessionTime", _) => carried(from_value(value).map(EventBody::SessionTime))?,
            ("CheckRun", _) => carried(from_value(value).map(EventBody::CheckRun))?,
            ("HoldPlaced", _) => carried(from_value(value).map(EventBody::HoldPlaced))?,
            ("HoldLifted", _) => carried(from_value(value).map(EventBody::HoldLifted))?,
            ("Reviewed", _) => carried(from_value(value).map(EventBody::Reviewed))?,
            ("Merged", _) => carried(from_value(value).map(EventBody::Merged))?,
            ("TargetMoved", _) => carried(from_value(value).map(EventBody::TargetMoved))?,
            ("MergeClaimed", _) => carried(from_value(value).map(EventBody::MergeClaimed))?,
            ("MentionsRead", _) => carried(from_value(value).map(EventBody::MentionsRead))?,
            ("DraftRead", _) => carried(from_value(value).map(EventBody::DraftRead))?,
            _ => {
                return Err(ResignError::UnknownKind {
                    id,
                    kind,
                    version: content.v,
                });
            }
        };
        Ok(OldEvent {
            id,
            kind,
            workforce: content.workforce,
            author: content.author,
            actor: content.actor,
            deps: content.deps,
            hlc: content.hlc,
            body,
            lane,
        })
    }

    fn stamp(&self) -> (Hlc, EventId) {
        (self.hlc, self.id)
    }
}

/// The log of a `wf export` by an older version, read.
pub struct Export {
    events: Vec<OldEvent>,
}

impl Export {
    pub fn read(exported: Vec<ExportedEvent>) -> Result<Self, ResignError> {
        let targets = PolicyTargets::read(&exported);
        let events = exported
            .into_iter()
            .map(|event| OldEvent::read(event, &targets))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Export { events })
    }

    /// The workforce the export is of; of a fork, the fork rather than its parents.
    pub fn workforce(&self) -> Result<WorkforceId, ResignError> {
        own_genesis(&self.events).map(|(workforce, _)| workforce)
    }

    /// The policy the new workforce gets: the one the old workforce ran on last, in the current
    /// form.
    pub fn policy(&self) -> Result<Policy, ResignError> {
        let (workforce, own) = own_genesis(&self.events)?;
        current_policy(&self.events, workforce, own).map(|(_, policy)| policy)
    }

    /// The sessions that have not ended, in the order they started.
    pub fn open_sessions(&self) -> Vec<OpenSession> {
        open_sessions(&self.events)
    }

    /// Signs the log again as one feed of `device`, under a new genesis signed by `principal`,
    /// the founder's key, and ends the sessions that have not ended as `ending` says. Fails when the log cannot be carried over whole, or when the new log
    /// would fold to other items than the export.
    pub fn resign(
        &self,
        device: &DeviceSigner,
        principal: &PrincipalSigner,
        ending: &EndSessions,
    ) -> Result<Resigned, ResignError> {
        resign(&self.events, device, principal, ending)
    }
}

fn resign(
    events: &[OldEvent],
    device: &DeviceSigner,
    principal: &PrincipalSigner,
    ending: &EndSessions,
) -> Result<Resigned, ResignError> {
    let (old_workforce, own) = own_genesis(events)?;
    if own.founder.principal != principal.key() {
        return Err(ResignError::NotFounder(old_workforce));
    }
    let founder = own.founder.principal;
    let aliases = aliases(events);
    let (policy_source, _) = current_policy(events, old_workforce, own)?;
    let open = open_sessions(events);
    match ending.other_devices {
        OtherDevices::MayRun => refuse_sessions_elsewhere(events, &open, device.key())?,
        OtherDevices::Stopped => {}
    }

    let genesis = Genesis {
        name: latest_name(events, old_workforce, own),
        founder: MemberSeed {
            principal: founder,
            handle: own.founder.handle.clone(),
            devices: vec![device.key()],
            previous: Vec::new(),
        },
        members: Vec::new(),
        policy: policy_source,
        forked_from: None,
    };
    let first_hlc = events
        .iter()
        .map(|event| event.hlc)
        .min()
        .expect("an export with a genesis has events");
    let genesis = EventBuilder::genesis(device.key(), Actor::Principal(founder), 0)
        .with_hlc(first_hlc)
        .sign(
            device,
            EventBody::Genesis(Signed::sign(principal, None, genesis)?),
        )?;
    let workforce = WorkforceId::from(genesis.id());

    let mut carried = Vec::new();
    let mut dropped: BTreeMap<String, usize> = BTreeMap::new();
    for event in events {
        let keep = match &event.body {
            OldBody::Carried(EventBody::DeviceProfile(_)) => event.author == device.key(),
            OldBody::Carried(_) => true,
            OldBody::Genesis(_) | OldBody::Policy(_) | OldBody::Renamed(_) | OldBody::Dropped => {
                false
            }
        };
        if keep {
            carried.push(event);
        } else {
            *dropped.entry(event.kind.clone()).or_default() += 1;
        }
    }
    carried.sort_by_key(|event| event.stamp());

    let mut text = Rewriter::new(events);
    let old_geneses: BTreeSet<EventId> = events
        .iter()
        .filter(|event| matches!(event.body, OldBody::Genesis(_)))
        .map(|event| event.id)
        .collect();
    let mut state = State::new();
    admit(&mut state, genesis.clone(), genesis.id(), "Genesis")?;
    let mut old_side = Vec::new();
    let mut signed = vec![genesis.clone()];
    let (mut previous, mut previous_old, mut hlc) = (genesis.id(), genesis.id(), first_hlc);
    for (index, event) in carried.into_iter().enumerate() {
        let principal = canonical(&aliases, event.actor.principal());
        if principal != founder {
            return Err(ResignError::OtherPrincipal {
                id: event.id,
                principal,
            });
        }
        let body = match &event.body {
            OldBody::Carried(body) => body.clone(),
            OldBody::Genesis(_) | OldBody::Policy(_) | OldBody::Renamed(_) | OldBody::Dropped => {
                unreachable!("only carried events are signed again")
            }
        };
        let body = text.rewrite(event.id, body);
        hlc = if event.hlc > hlc {
            event.hlc
        } else {
            Hlc::next_after(hlc, 0).expect("an exported clock below the maximum")
        };
        let seq = index as u64 + 2;
        let rename = |id: EventId| match text.renamed.get(&id) {
            Some((new, _)) => *new,
            None if old_geneses.contains(&id) => genesis.id(),
            None => id,
        };
        let new_body = rename_body(&body, &rename);
        let content = EventContent {
            v: EVENT_VERSION,
            workforce: Some(workforce),
            author: device.key(),
            actor: rename_actor(&event.actor, founder, &rename),
            seq,
            prev: Some(previous),
            deps: renamed_deps(&event.deps, &text.renamed, &old_geneses, genesis.id()),
            hlc,
            body: new_body,
        };
        let new = Event::sign_content(content, device)?;
        let kind = new.content.body.name();
        let id = new.id();
        admit(&mut state, new.clone(), event.id, kind)?;
        text.renamed.insert(event.id, (id, kind));
        let old_content = EventContent {
            v: EVENT_VERSION,
            workforce: Some(workforce),
            author: device.key(),
            actor: rename_actor(&event.actor, founder, &|id| id),
            seq,
            prev: Some(previous_old),
            deps: Vec::new(),
            hlc,
            body,
        };
        old_side.push((event.id, Event::sign_content(old_content, device)?));
        signed.push(new);
        previous = id;
        previous_old = event.id;
    }

    let mut old_state = State::new();
    old_state.apply(&genesis, genesis.id(), Origin::Own);
    for (id, event) in &old_side {
        old_state.apply(event, *id, Origin::Own);
    }
    let mut ended = Vec::new();
    for session in &open {
        let new = renamed(&text.renamed, session.id).expect("every session is carried over");
        let head = ending.heads.get(&session.id).copied();
        let (events, head) = interrupt(&mut state, device, ending.now_ms, session.id, new, head)?;
        signed.extend(events);
        ended.push(EndedSession {
            old: session.id,
            new,
            task: renamed(&text.renamed, session.task).expect("a session is on a carried task"),
            head,
        });
    }
    compare(&old_state, &state, &text.renamed, &ended)?;
    let laned = laned(events, &latest_policy(events, old_workforce, own))
        .into_iter()
        .filter_map(|(task, lane)| {
            let task = renamed(&text.renamed, task)?;
            Some(LanedTask { task, lane })
        })
        .collect();

    Ok(Resigned {
        old_workforce,
        workforce,
        events: signed,
        renamed: text.renamed,
        dropped,
        ended,
        laned,
    })
}

/// Ends the live session `new`, which was `old`, in `state`, and returns the events that do and
/// the head they name: what the daemon writes for a session it cannot resume.
fn interrupt(
    state: &mut State,
    device: &DeviceSigner,
    now_ms: u64,
    old: SessionId,
    new: SessionId,
    head: Option<CommitId>,
) -> Result<(Vec<Event>, Option<CommitId>), ResignError> {
    let Closing {
        reason,
        actor,
        message: _,
        note: _,
        head,
    } = state
        .closing(
            new,
            &SessionEnd::Interruption(Interruption::Interrupted),
            head,
        )
        .expect("the session is in the new log");
    let task = state
        .session(new)
        .expect("the session is in the new log")
        .task();
    let mut bodies = Vec::new();
    match state.after_end(new, reason, head) {
        Some(AfterEnd::MoveTo(to)) => bodies.push(EventBody::TaskMoved(TaskMoved {
            task,
            to,
            by_session: Some(new),
            because: None,
        })),
        Some(AfterEnd::Nothing) | None => {}
        Some(AfterEnd::MergeThenDone { .. }) => {
            unreachable!("an interrupted session submits nothing")
        }
    }
    bodies.push(EventBody::SessionEnded(SessionEnded {
        session: new,
        reason,
        because: None,
        head,
    }));
    let mut events = Vec::new();
    for body in bodies {
        let kind = body.name();
        let event = state
            .builder(device.key(), actor.clone(), now_ms)?
            .sign(device, body)?;
        admit(state, event.clone(), event_id(old), kind)?;
        events.push(event);
    }
    Ok((events, head))
}

fn admit(
    state: &mut State,
    event: Event,
    old: EventId,
    kind: &'static str,
) -> Result<(), ResignError> {
    let received =
        state
            .receive(event, Trust::Untrusted)
            .map_err(|invalid| ResignError::Refused {
                id: old,
                kind,
                invalid,
            })?;
    match received.disposition {
        Disposition::Applied => Ok(()),
        Disposition::Pending | Disposition::Duplicate => Err(ResignError::Waits { id: old, kind }),
    }
}

/// The genesis of the workforce the export is of: of a fork, the export holds the geneses of its
/// parents too, which it names as forked from.
fn own_genesis(events: &[OldEvent]) -> Result<(WorkforceId, &Genesis), ResignError> {
    let geneses: Vec<(EventId, &Genesis)> = events
        .iter()
        .filter_map(|event| match &event.body {
            OldBody::Genesis(genesis) => Some((event.id, genesis)),
            OldBody::Policy(_) | OldBody::Renamed(_) | OldBody::Dropped | OldBody::Carried(_) => {
                None
            }
        })
        .collect();
    let parents: BTreeSet<WorkforceId> = geneses
        .iter()
        .filter_map(|(_, genesis)| genesis.forked_from.as_ref())
        .map(|point| point.workforce)
        .collect();
    let own: Vec<_> = geneses
        .into_iter()
        .filter(|(id, _)| !parents.contains(&WorkforceId::from(*id)))
        .collect();
    match own.as_slice() {
        [] => Err(ResignError::NoGenesis),
        [(id, genesis)] => Ok((WorkforceId::from(*id), genesis)),
        several => Err(ResignError::SeveralWorkforces(several.len())),
    }
}

/// Keys that members of a fork used in its parents, by the key that replaced them.
fn aliases(events: &[OldEvent]) -> BTreeMap<PrincipalKey, PrincipalKey> {
    let mut aliases = BTreeMap::new();
    for event in events {
        if let OldBody::Genesis(genesis) = &event.body {
            for seed in std::iter::once(&genesis.founder).chain(&genesis.members) {
                for previous in &seed.previous {
                    aliases.insert(*previous, seed.principal);
                }
            }
        }
    }
    aliases
}

fn canonical(aliases: &BTreeMap<PrincipalKey, PrincipalKey>, key: PrincipalKey) -> PrincipalKey {
    let mut key = key;
    // A fork of a fork may have replaced a key twice.
    while let Some(next) = aliases.get(&key).filter(|next| **next != key) {
        key = *next;
    }
    key
}

/// The policy the workforce of the export ran on last: of its genesis and its own policy events,
/// the latest. Those of the parents of a fork never applied to it.
fn latest_policy(events: &[OldEvent], workforce: WorkforceId, own: &Genesis) -> String {
    latest(events, workforce, &own.policy, |body| match body {
        OldBody::Policy(policy) => Some(policy),
        OldBody::Genesis(_) | OldBody::Renamed(_) | OldBody::Dropped | OldBody::Carried(_) => None,
    })
}

/// The latest policy in the current form, as its source and read.
fn current_policy(
    events: &[OldEvent],
    workforce: WorkforceId,
    own: &Genesis,
) -> Result<(String, Policy), ResignError> {
    let source = policy_in_current_form(&latest_policy(events, workforce, own))
        .map_err(ResignError::Policy)?;
    let policy = Policy::parse(&source).map_err(ResignError::Policy)?;
    Ok((source, policy))
}

/// The name the workforce of the export had last, as [`latest_policy`].
fn latest_name(events: &[OldEvent], workforce: WorkforceId, own: &Genesis) -> String {
    latest(events, workforce, &own.name, |body| match body {
        OldBody::Renamed(name) => Some(name),
        OldBody::Genesis(_) | OldBody::Policy(_) | OldBody::Dropped | OldBody::Carried(_) => None,
    })
}

fn latest(
    events: &[OldEvent],
    workforce: WorkforceId,
    of_genesis: &str,
    value: impl Fn(&OldBody) -> Option<&String>,
) -> String {
    events
        .iter()
        .filter(|event| event.workforce == Some(workforce))
        .filter_map(|event| Some((event.stamp(), value(&event.body)?)))
        .max_by_key(|(stamp, _)| *stamp)
        .map_or_else(|| of_genesis.to_string(), |(_, value)| value.clone())
}

/// The tasks whose lane was not the one `policy`, the old one, gave to tasks, with that lane.
fn laned(events: &[OldEvent], policy: &str) -> BTreeMap<TaskId, String> {
    let mut sets: Vec<_> = events
        .iter()
        .filter_map(|event| Some((event.stamp(), event.lane.as_ref()?)))
        .collect();
    sets.sort_by_key(|(stamp, _)| *stamp);
    let mut lanes = BTreeMap::new();
    for (_, set) in sets {
        lanes.insert(set.task, set.lane.clone());
    }
    let of_tasks = lane_of_tasks(policy);
    lanes
        .into_iter()
        .filter_map(|(task, lane)| Some((task, lane?)))
        .filter(|(_, lane)| *lane != of_tasks)
        .collect()
}

/// The lane an old policy gave to tasks that named none, in `[tasks]` or, in version 2, in
/// `[types.task]`.
fn lane_of_tasks(policy: &str) -> String {
    let policy: toml::Table = policy.parse().unwrap_or_default();
    policy
        .get("tasks")
        .or_else(|| policy.get("types")?.get("task"))
        .and_then(|tasks| tasks.get("lane")?.as_str())
        .unwrap_or(DEFAULT_LANE)
        .to_string()
}

/// An old policy without its types and lanes. The comment at its top, up to the last blank line
/// before its first key or table, is about the whole policy and stays also when that goes.
fn policy_in_current_form(source: &str) -> Result<String, PolicyError> {
    let new = policy_without_lanes(&policy_without_types(source)?)?;
    let comment: String = source
        .split_inclusive('\n')
        .take_while(|line| line.trim().is_empty() || line.starts_with('#'))
        .collect();
    let header = comment
        .rfind("\n\n")
        .map_or("", |blank_line| &comment[..blank_line + 2]);
    if new == source {
        return Ok(new);
    }
    let rest = new.strip_prefix(header).unwrap_or(&new);
    Ok(format!("{header}{}", rest.trim_start_matches('\n')))
}

/// The policy without `[lanes]` and the `lane` of `[tasks]`: the roles of agents say what the
/// lanes were used for.
fn policy_without_lanes(source: &str) -> Result<String, PolicyError> {
    use toml_edit::{DocumentMut, Item};
    let mut document: DocumentMut = source
        .parse()
        .map_err(|error: toml_edit::TomlError| PolicyError::Parse(error.to_string()))?;
    document.remove("lanes");
    if let Some(tasks) = document.get_mut("tasks").and_then(Item::as_table_like_mut) {
        tasks.remove("lane");
    }
    Ok(document.to_string())
}

/// The policy of version 2 without types: `[tasks]` takes the review level and recovery
/// level of `[types.task]`, and the types go. A task type without a review level was not
/// reviewed, and one without a recovery level went to the principal after the first unsuccessful
/// attempt: `[tasks]` then names a level that does the same, added as `none` when there is none.
fn policy_without_types(source: &str) -> Result<String, PolicyError> {
    use toml_edit::{Array, ArrayOfTables, DocumentMut, Item, Table, value};
    let unreadable = |error: &dyn std::fmt::Display| PolicyError::Parse(error.to_string());
    let mut document: DocumentMut = source.parse().map_err(|error| unreadable(&error))?;
    let Some(types) = document.remove("types") else {
        return Ok(source.to_string());
    };
    let of_task = |key: &str| {
        types
            .get("task")
            .and_then(|task| task.get(key))
            .and_then(Item::as_str)
            .map(str::to_string)
    };
    let levels: Policy =
        toml::from_str(&document.to_string()).map_err(|error| unreadable(&error))?;
    let mut add_level = |key: &str, steps: Array| {
        let mut level = Table::new();
        level.insert("name", value("none"));
        level.insert("steps", value(steps));
        document
            .entry(key)
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .expect("the policy read, so its levels are an array of tables")
            .push(level);
        "none".to_string()
    };
    let review = of_task("review").unwrap_or_else(|| {
        match levels.review.iter().find(|level| level.steps.is_empty()) {
            Some(level) => level.name.to_string(),
            None => add_level("review", Array::new()),
        }
    });
    let recovery = of_task("recovery").unwrap_or_else(|| {
        let to_the_principal =
            |level: &&crate::policy::RecoveryLevelConfig| level.steps == [RecoveryStep::Principal];
        match levels.recovery.iter().find(to_the_principal) {
            Some(level) => level.name.to_string(),
            None => add_level("recovery", Array::from_iter(["principal"])),
        }
    });
    let mut tasks = Table::new();
    tasks
        .decor_mut()
        .set_prefix("\n# What every task has unless it names its own.\n");
    tasks.insert("review", value(review));
    tasks.insert("recovery", value(recovery));
    document.insert("tasks", Item::Table(tasks));
    Ok(document.to_string())
}

fn open_sessions(events: &[OldEvent]) -> Vec<OpenSession> {
    let mut open = BTreeMap::new();
    let mut ended = BTreeSet::new();
    for event in events {
        match &event.body {
            OldBody::Carried(EventBody::SessionStarted(started)) => {
                let session = OpenSession {
                    id: event.id.into(),
                    task: started.task,
                    role: started.role.clone(),
                    device: event.author,
                };
                open.insert(event.stamp(), session);
            }
            OldBody::Carried(EventBody::SessionEnded(end)) => {
                ended.insert(end.session);
            }
            OldBody::Carried(_)
            | OldBody::Genesis(_)
            | OldBody::Policy(_)
            | OldBody::Renamed(_)
            | OldBody::Dropped => {}
        }
    }
    open.into_values()
        .filter(|session| !ended.contains(&session.id))
        .collect()
}

/// Another device's daemon may still run its session on the old version: ending it here would
/// leave the work it goes on with out of the new log.
fn refuse_sessions_elsewhere(
    events: &[OldEvent],
    open: &[OpenSession],
    device: DeviceKey,
) -> Result<(), ResignError> {
    let elsewhere: Vec<String> = open
        .iter()
        .filter(|session| session.device != device)
        .map(|session| {
            let name = events
                .iter()
                .filter(|event| event.author == session.device)
                .filter_map(|event| match &event.body {
                    OldBody::Carried(EventBody::DeviceProfile(profile)) => {
                        Some((event.stamp(), profile.name.to_string()))
                    }
                    OldBody::Carried(_)
                    | OldBody::Genesis(_)
                    | OldBody::Policy(_)
                    | OldBody::Renamed(_)
                    | OldBody::Dropped => None,
                })
                .max()
                .map_or_else(|| session.device.fmt_short(), |(_, name)| name);
            format!("{} on {name}", session.id.short())
        })
        .collect();
    match elsewhere.is_empty() {
        true => Ok(()),
        false => Err(ResignError::SessionsElsewhere(elsewhere)),
    }
}

fn renamed_deps(
    deps: &[EventId],
    renamed: &BTreeMap<EventId, (EventId, &'static str)>,
    old_geneses: &BTreeSet<EventId>,
    genesis: EventId,
) -> Vec<EventId> {
    let mut new: Vec<EventId> = deps
        .iter()
        .filter_map(|dep| match renamed.get(dep) {
            Some((new, _)) => Some(*new),
            None => old_geneses.contains(dep).then_some(genesis),
        })
        .collect();
    new.sort();
    new.dedup();
    new
}

fn rename_actor(
    actor: &Actor,
    founder: PrincipalKey,
    rename: &impl Fn(EventId) -> EventId,
) -> Actor {
    match actor {
        Actor::Principal(_) => Actor::Principal(founder),
        Actor::Daemon(_) => Actor::Daemon(founder),
        Actor::Agent { agent, session } => Actor::Agent {
            agent: AgentId {
                principal: founder,
                name: agent.name.clone(),
            },
            session: rename_id(*session, rename),
        },
    }
}

fn rename_id<T: HashId + From<EventId>>(id: T, rename: &impl Fn(EventId) -> EventId) -> T {
    T::from(rename(event_id(id)))
}

fn rename_ids<T: HashId + From<EventId>>(
    ids: &[T],
    rename: &impl Fn(EventId) -> EventId,
) -> Vec<T> {
    ids.iter().map(|id| rename_id(*id, rename)).collect()
}

fn rename_set_change<T: Clone>(
    change: &SetChange<T>,
    value: impl Fn(&T) -> T,
    rename: &impl Fn(EventId) -> EventId,
) -> SetChange<T> {
    match change {
        SetChange::Add(added) => SetChange::Add(value(added)),
        SetChange::Remove {
            value: removed,
            observed,
        } => SetChange::Remove {
            value: value(removed),
            observed: observed.iter().map(|id| rename(*id)).collect(),
        },
    }
}

/// `body` with every id it names renamed.
fn rename_body(body: &EventBody, rename: &impl Fn(EventId) -> EventId) -> EventBody {
    let item = |id: TaskId| rename_id(id, rename);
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
        | EventBody::TargetMoved(_)
        | EventBody::BundleCreated(_)
        | EventBody::HoldPlaced(_)
        | EventBody::DeviceRemoved(_)
        | EventBody::OwnerAdded(_)
        | EventBody::OwnerRemoved(_)
        | EventBody::MemberRemoved(_)
        | EventBody::Unknown { .. } => body.clone(),
        EventBody::TaskCreated(created) => EventBody::TaskCreated(TaskCreated {
            bundle: created.bundle.map(|bundle| rename_id(bundle, rename)),
            depends_on: rename_ids(&created.depends_on, rename),
            ..created.clone()
        }),
        EventBody::HoldLifted(lifted) => EventBody::HoldLifted(crate::event::HoldLifted {
            hold: rename(lifted.hold),
        }),
        EventBody::TaskEdited(edited) => {
            let mut edited = edited.clone();
            edited.task = item(edited.task);
            for change in &mut edited.changes {
                match change {
                    Change::Labels(labels) => {
                        *labels = rename_set_change(labels, Clone::clone, rename)
                    }
                    Change::Requires(requires) => {
                        *requires = rename_set_change(requires, Clone::clone, rename);
                    }
                    Change::Title(_)
                    | Change::Body(_)
                    | Change::Priority(_)
                    | Change::ReviewLevel(_)
                    | Change::StepDone { .. }
                    | Change::RecoveryLevel(_)
                    | Change::Target(_) => {}
                    Change::Bundle(bundle) => {
                        *bundle = bundle.map(|bundle| rename_id(bundle, rename));
                    }
                }
            }
            EventBody::TaskEdited(edited)
        }
        EventBody::TaskMoved(moved) => EventBody::TaskMoved(TaskMoved {
            task: item(moved.task),
            to: moved.to,
            by_session: moved.by_session.map(|session| rename_id(session, rename)),
            because: moved.because.map(|comment| rename_id(comment, rename)),
        }),
        EventBody::TaskLinked(linked) => EventBody::TaskLinked(TaskLinked {
            task: item(linked.task),
            depends_on: rename_set_change(&linked.depends_on, |target| item(*target), rename),
        }),
        EventBody::ItemArchived(reference) => EventBody::ItemArchived(ItemRef {
            item: rename_id(reference.item, rename),
        }),
        EventBody::ItemUnarchived(reference) => EventBody::ItemUnarchived(ItemRef {
            item: rename_id(reference.item, rename),
        }),
        EventBody::Commented(comment) => {
            let mut comment = comment.clone();
            comment.item = rename_id(comment.item, rename);
            comment.resolves = rename_ids(&comment.resolves, rename);
            EventBody::Commented(comment)
        }
        EventBody::SessionStarted(started) => {
            let mut started = started.clone();
            started.task = item(started.task);
            EventBody::SessionStarted(started)
        }
        EventBody::SessionUsage(counted) => EventBody::SessionUsage(crate::event::SessionUsage {
            session: rename_id(counted.session, rename),
            usage: counted.usage.clone(),
        }),
        EventBody::SessionTime(counted) => EventBody::SessionTime(crate::event::SessionTime {
            session: rename_id(counted.session, rename),
            tool_time: counted.tool_time.clone(),
        }),
        EventBody::MentionsRead(read) => EventBody::MentionsRead(crate::event::MentionsRead {
            item: rename_id(read.item, rename),
            up_to: rename_id(read.up_to, rename),
        }),
        EventBody::DraftRead(read) => EventBody::DraftRead(crate::event::DraftRead {
            item: rename_id(read.item, rename),
        }),
        EventBody::SessionEnded(ended) => {
            let mut ended = ended.clone();
            ended.session = rename_id(ended.session, rename);
            ended.because = ended.because.map(|comment| rename_id(comment, rename));
            EventBody::SessionEnded(ended)
        }
        EventBody::Reviewed(reviewed) => {
            let mut reviewed = reviewed.clone();
            reviewed.task = item(reviewed.task);
            reviewed.because = reviewed.because.map(|comment| rename_id(comment, rename));
            EventBody::Reviewed(reviewed)
        }
        EventBody::Merged(merged) => {
            let mut merged = merged.clone();
            merged.task = item(merged.task);
            EventBody::Merged(merged)
        }
        EventBody::MergeClaimed(claimed) => {
            let mut claimed = claimed.clone();
            claimed.task = item(claimed.task);
            EventBody::MergeClaimed(claimed)
        }
        EventBody::BundleEdited(edited) => EventBody::BundleEdited(crate::event::BundleEdited {
            bundle: rename_id(edited.bundle, rename),
            changes: edited.changes.clone(),
        }),
        EventBody::BundleMoved(moved) => EventBody::BundleMoved(crate::event::BundleMoved {
            bundle: rename_id(moved.bundle, rename),
            to: moved.to,
            because: moved.because.map(|comment| rename_id(comment, rename)),
        }),
        EventBody::CheckRun(run) => EventBody::CheckRun(crate::event::CheckRun {
            task: item(run.task),
            stage: match run.stage {
                crate::event::CheckStage::Submission { session } => {
                    crate::event::CheckStage::Submission {
                        session: rename_id(session, rename),
                    }
                }
                crate::event::CheckStage::Merge => crate::event::CheckStage::Merge,
            },
            ..run.clone()
        }),
    }
}

/// Rewrites the references in texts to the new ids, and the steps a changed text renames.
struct Rewriter {
    items: PrefixIndex<ItemId>,
    comments: BTreeMap<ItemId, Vec<CommentId>>,
    /// The steps of each item whose text a rewritten reference changed, by their old id.
    steps: BTreeMap<ItemId, BTreeMap<StepId, StepId>>,
    renamed: BTreeMap<EventId, (EventId, &'static str)>,
}

impl Rewriter {
    fn new(events: &[OldEvent]) -> Self {
        let mut items = Vec::new();
        let mut comments: BTreeMap<ItemId, Vec<CommentId>> = BTreeMap::new();
        for event in events {
            match &event.body {
                OldBody::Carried(EventBody::TaskCreated(_) | EventBody::BundleCreated(_)) => {
                    items.push(ItemId::from(event.id))
                }
                OldBody::Carried(EventBody::Commented(comment)) => comments
                    .entry(comment.item)
                    .or_default()
                    .push(CommentId::from(event.id)),
                OldBody::Carried(_)
                | OldBody::Genesis(_)
                | OldBody::Policy(_)
                | OldBody::Renamed(_)
                | OldBody::Dropped => {}
            }
        }
        Rewriter {
            items: PrefixIndex::new(items),
            comments,
            steps: BTreeMap::new(),
            renamed: BTreeMap::new(),
        }
    }

    /// The texts of the body of event `id` with their references rewritten, and the steps it
    /// names renamed with them.
    fn rewrite(&mut self, id: EventId, body: EventBody) -> EventBody {
        match body {
            EventBody::TaskCreated(mut created) => {
                let item = ItemId::from(id);
                created.title = self.text(&created.title);
                let text = self.text(&created.body);
                self.note_steps(item, &created.body, &text);
                created.body = text;
                EventBody::TaskCreated(created)
            }
            EventBody::TaskEdited(mut edited) => {
                for change in &mut edited.changes {
                    match change {
                        Change::Title(title) => *title = self.text(title),
                        Change::Body(body) => {
                            let text = self.text(body);
                            self.note_steps(edited.task.into(), body, &text);
                            *body = text;
                        }
                        Change::StepDone { step, .. } => {
                            *step = self.step(edited.task.into(), *step)
                        }
                        Change::Priority(_)
                        | Change::Labels(_)
                        | Change::Requires(_)
                        | Change::ReviewLevel(_)
                        | Change::RecoveryLevel(_)
                        | Change::Bundle(_)
                        | Change::Target(_) => {}
                    }
                }
                EventBody::TaskEdited(edited)
            }
            EventBody::BundleCreated(mut created) => {
                created.title = self.text(&created.title);
                created.body = self.text(&created.body);
                EventBody::BundleCreated(created)
            }
            EventBody::BundleEdited(mut edited) => {
                for change in &mut edited.changes {
                    match change {
                        BundleChange::Title(text) | BundleChange::Body(text) => {
                            *text = self.text(text)
                        }
                        BundleChange::Priority(_) | BundleChange::Target(_) => {}
                    }
                }
                EventBody::BundleEdited(edited)
            }
            EventBody::Commented(mut comment) => {
                comment.text = self.text(&comment.text);
                comment.step = comment.step.map(|step| self.step(comment.item, step));
                EventBody::Commented(comment)
            }
            body @ (EventBody::Genesis(_)
            | EventBody::PolicySet(_)
            | EventBody::WorkforceRenamed(_)
            | EventBody::AgentDefined(_)
            | EventBody::AgentRemoved(_)
            | EventBody::InviteCreated(_)
            | EventBody::DeviceBound(_)
            | EventBody::MemberJoined(_)
            | EventBody::DeviceProfile(_)
            | EventBody::ForkAnnounced(_)
            | EventBody::TaskMoved(_)
            | EventBody::TaskLinked(_)
            | EventBody::ItemArchived(_)
            | EventBody::ItemUnarchived(_)
            | EventBody::SessionStarted(_)
            | EventBody::SessionEnded(_)
            | EventBody::SessionUsage(_)
            | EventBody::SessionTime(_)
            | EventBody::Reviewed(_)
            | EventBody::Merged(_)
            | EventBody::TargetMoved(_)
            | EventBody::MergeClaimed(_)
            | EventBody::BundleMoved(_)
            | EventBody::CheckRun(_)
            | EventBody::MentionsRead(_)
            | EventBody::DraftRead(_)
            | EventBody::HoldPlaced(_)
            | EventBody::HoldLifted(_)
            | EventBody::DeviceRemoved(_)
            | EventBody::OwnerAdded(_)
            | EventBody::OwnerRemoved(_)
            | EventBody::MemberRemoved(_)
            | EventBody::Unknown { .. }) => body,
        }
    }

    /// `text` with each reference outside code that resolves to an item, or a comment on one,
    /// that has a new id written with the new id, as long a prefix as before and no shorter
    /// than usual.
    fn text(&self, text: &str) -> String {
        let found = refs::parse(text);
        refs::rewrite_item_refs(text, |token| {
            if !found.contains(token) {
                return None;
            }
            match token {
                Token::ItemRef(prefix) => {
                    let (_, new) = self.item(prefix)?;
                    Some(prefix_of(new, prefix.len().max(SHORT_ID_LEN)))
                }
                Token::CommentRef { item, comment } => {
                    let (old_item, new_item) = self.item(item)?;
                    let old = crate::id::resolve_prefix(
                        comment,
                        self.comments.get(&old_item)?.iter().copied(),
                    )
                    .ok()?;
                    let new = renamed(&self.renamed, old)?;
                    Some(format!(
                        "{}/{}",
                        prefix_of(new_item, item.len().max(SHORT_ID_LEN)),
                        prefix_of(new, comment.len().max(SHORT_COMMENT_ID_LEN))
                    ))
                }
                Token::Mention(_) => None,
            }
        })
    }

    fn item(&self, prefix: &str) -> Option<(ItemId, ItemId)> {
        let old = self.items.resolve(prefix).ok()?;
        Some((old, renamed(&self.renamed, old)?))
    }

    fn note_steps(&mut self, item: ItemId, old: &str, new: &str) {
        if old == new {
            return;
        }
        let (Ok(old), Ok(new)) = (Body::parse(old), Body::parse(new)) else {
            return;
        };
        let steps = self.steps.entry(item).or_default();
        for (old, new) in old.steps().zip(new.steps()) {
            if old.id != new.id {
                steps.insert(old.id, new.id);
            }
        }
    }

    fn step(&self, item: ItemId, step: StepId) -> StepId {
        self.steps
            .get(&item)
            .and_then(|steps| steps.get(&step))
            .copied()
            .unwrap_or(step)
    }
}

fn prefix_of(id: impl HashId, length: usize) -> String {
    let text = id.to_base32();
    text[..length.min(text.len())].to_string()
}

/// The compared fields of an item by name, each as text, ids renamed.
type Fields = Vec<(&'static str, String)>;

/// What the comparison looks at, ids renamed. Both sides were read from the export in the current
/// form, so what its version lacked or had besides (targets, lanes) differs on neither.
#[derive(PartialEq, Eq)]
struct Folded {
    /// Every agent's definition, as text, or that it was removed.
    agents: BTreeMap<AgentId, String>,
    tasks: BTreeMap<TaskId, Fields>,
    bundles: BTreeMap<BundleId, Fields>,
    sessions: BTreeMap<SessionId, FoldedSession>,
    target_chains: BTreeMap<BranchName, Vec<EventId>>,
}

#[derive(PartialEq, Eq)]
struct FoldedSession {
    task: TaskId,
    /// Its agent and role, as text.
    who: String,
    ended: Option<EndReason>,
    head: Option<CommitId>,
}

/// Refuses a new log that folds to anything but what the old one does once `ended`, the sessions
/// that were open, end interrupted and the tasks they were working on are open again.
fn compare(
    old: &State,
    new: &State,
    renamed: &BTreeMap<EventId, (EventId, &'static str)>,
    ended: &[EndedSession],
) -> Result<(), ResignError> {
    let rename = |id: EventId| renamed.get(&id).map_or(id, |(new, _)| *new);
    let mut before = folded(old, &rename);
    for session in ended {
        let Some(folded) = before.sessions.get_mut(&session.new) else {
            return Err(ResignError::Mismatch(format!(
                "session {} is not in the export",
                session.new
            )));
        };
        folded.ended = Some(EndReason::Interrupted);
        folded.head = session.head.or(folded.head);
        let working = old
            .session(session.old)
            .filter(|session| session.role() == SessionRole::Work)
            .filter(|session| old.live_state(session.task()) == Some(TaskState::Active));
        if working.is_some()
            && let Some(fields) = before.tasks.get_mut(&folded.task)
        {
            for (name, value) in fields {
                if *name == "state" {
                    *value = text(TaskState::Open);
                }
            }
        }
    }
    let after = folded(new, &|id| id);
    compare_items("task", &before.tasks, &after.tasks)?;
    compare_items("bundle", &before.bundles, &after.bundles)?;
    if before.sessions != after.sessions {
        let differs = before
            .sessions
            .iter()
            .find(|(session, was)| after.sessions.get(*session) != Some(*was))
            .map_or_else(
                || "another session".to_string(),
                |(session, _)| format!("session {session}"),
            );
        return Err(ResignError::Mismatch(format!("{differs} differs")));
    }
    if before.agents != after.agents {
        return Err(ResignError::Mismatch("the agents differ".into()));
    }
    if before.target_chains != after.target_chains {
        return Err(ResignError::Mismatch(
            "the chains of the targets differ".into(),
        ));
    }
    Ok(())
}

/// Refuses items of one `kind` that are not the same ones with the same fields.
fn compare_items<Id: Ord + Display>(
    kind: &str,
    before: &BTreeMap<Id, Fields>,
    after: &BTreeMap<Id, Fields>,
) -> Result<(), ResignError> {
    for (id, fields) in before {
        let Some(new_fields) = after.get(id) else {
            return Err(ResignError::Mismatch(format!("{kind} {id} is missing")));
        };
        for ((name, was), (_, is)) in fields.iter().zip(new_fields) {
            if was != is {
                return Err(ResignError::Mismatch(format!(
                    "the {name} of {kind} {id} is {is}, not {was}"
                )));
            }
        }
    }
    match after.keys().find(|id| !before.contains_key(id)) {
        Some(id) => Err(ResignError::Mismatch(format!(
            "{kind} {id} is not in the export"
        ))),
        None => Ok(()),
    }
}

fn text(value: impl Debug) -> String {
    format!("{value:?}")
}

fn folded(state: &State, rename: &impl Fn(EventId) -> EventId) -> Folded {
    let Some(workforce) = &state.workforce else {
        return Folded {
            agents: BTreeMap::new(),
            tasks: BTreeMap::new(),
            bundles: BTreeMap::new(),
            sessions: BTreeMap::new(),
            target_chains: BTreeMap::new(),
        };
    };
    let id = |id: EventId| rename(id);
    let item_id = |item: TaskId| rename_id(item, rename);
    let comment_id = |comment: CommentId| rename_id(comment, rename);
    let comments = |item: &Item| {
        let comments: BTreeMap<CommentId, _> = item
            .comments
            .iter()
            .map(|(comment, folded)| {
                let resolved = folded.resolved().map(|resolved| comment_id(resolved.by));
                (comment_id(*comment), (folded.kind, folded.step, resolved))
            })
            .collect();
        text(comments)
    };
    let tasks = workforce
        .tasks
        .values()
        .map(|item| {
            let verdicts: BTreeMap<EventId, _> = item
                .verdicts
                .iter()
                .map(|(event, review)| {
                    let verdict = (review.commit, review.verdict, review.round_limit_reached);
                    (id(*event), verdict)
                })
                .collect();
            let merges: BTreeMap<EventId, _> = item
                .merges
                .iter()
                .map(|(event, merge)| (id(*event), (merge.reviewed, merge.commit, merge.lost)))
                .collect();
            let claims: BTreeMap<EventId, _> = item
                .merge_claims
                .iter()
                .map(|(event, claim)| (id(*event), claim.commit))
                .collect();
            let depends_on: BTreeSet<TaskId> = item
                .depends_on
                .values()
                .map(|target| item_id(*target))
                .collect();
            let marks: BTreeMap<StepId, bool> = item
                .step_marks
                .iter()
                .map(|(step, mark)| (*step, *mark.value()))
                .collect();
            let fields = vec![
                ("title", text(item.title())),
                ("body", text(item.item().written_body().render())),
                ("state", text(item.state.value())),
                ("priority", text(item.priority.value())),
                ("review level", text(item.review.value())),
                ("recovery level", text(item.recovery.value())),
                ("labels", text(item.labels.values().collect::<Vec<_>>())),
                (
                    "requirements",
                    text(item.requires.values().collect::<Vec<_>>()),
                ),
                ("dependencies", text(depends_on)),
                ("archived", text(item.item.archived.value().is_some())),
                ("ticked steps", text(marks)),
                ("comments", comments(item.item())),
                ("verdicts", text(verdicts)),
                ("merges", text(merges)),
                ("merge claims", text(claims)),
                (
                    "bundle",
                    text(item.bundle().map(|bundle| rename_id(bundle, rename))),
                ),
                ("target", text(item.own_target())),
            ];
            (item_id(item.id()), fields)
        })
        .collect();
    let bundles = workforce
        .bundles
        .values()
        .map(|bundle| {
            let item = bundle.item();
            let fields = vec![
                ("title", text(bundle.title())),
                ("body", text(item.written_body().render())),
                ("state", text(bundle.state())),
                ("priority", text(bundle.priority())),
                ("target", text(bundle.target())),
                ("comments", comments(item)),
                ("archived", text(item.archived_at().is_some())),
            ];
            (rename_id(bundle.id(), rename), fields)
        })
        .collect();
    let sessions = workforce
        .sessions
        .values()
        .map(|session| {
            let folded = FoldedSession {
                task: item_id(session.task()),
                who: text((&session.agent().name, session.role())),
                ended: session.ended().map(|ended| ended.reason),
                head: session.head(),
            };
            (rename_id(session.id(), rename), folded)
        })
        .collect();
    let target_chains = workforce
        .target_chains
        .iter()
        .map(|(target, chain)| {
            let moves = chain.chain().map(|step| id(step.event())).collect();
            (target.clone(), moves)
        })
        .collect();
    let agents = workforce
        .agents
        .iter()
        .map(|(agent, definition)| (agent.clone(), text(definition.value())))
        .collect();
    Folded {
        agents,
        tasks,
        bundles,
        sessions,
        target_chains,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::DeviceProfile;
    use crate::testing::{
        Fixture, archive, branch, bundle_moved, comment, create, create_bundle, create_placed,
        create_with_body, define_agent, define_supervisor, edit, edit_bundle, end_session_at,
        merged_onto, moved, put_in_bundle, start_review, start_session, target_moved,
    };

    fn ending() -> EndSessions {
        EndSessions {
            now_ms: 100_000,
            other_devices: OtherDevices::MayRun,
            heads: BTreeMap::new(),
        }
    }

    /// The line `wf export` writes for `event`, marked as of version 2, as far as an import reads
    /// it: an `TaskCreated` without a type or a recovery level reads as one of a task without one.
    fn exported(event: &Event) -> ExportedEvent {
        let mut content = serde_json::to_value(&event.content).unwrap();
        content["v"] = TYPED_VERSION.into();
        let mut body = payload_v4(event);
        // Version 2 said item where the current version says task.
        if let Some(fields) = body.as_object_mut()
            && let Some(task) = fields.remove("task")
        {
            fields.insert("item".to_string(), task);
        }
        content["body"] = body;
        let kind = event.content.body.name();
        ExportedEvent {
            id: event.id(),
            kind: kind
                .strip_prefix("Task")
                .map_or(kind.to_string(), |rest| format!("Item{rest}")),
            content,
        }
    }

    /// The body of `body` as `wf export` writes it.
    fn payload(body: &EventBody) -> Value {
        struct Payload<'a>(&'a EventBody);
        impl serde::Serialize for Payload<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.0.serialize_payload(serializer)
            }
        }
        serde_json::to_value(Payload(body)).unwrap()
    }

    /// The body of `event` as version 5 showed it: an agent in the `default` lane, and a task
    /// without a lane of its own.
    fn payload_v5(event: &Event) -> Value {
        let mut body = payload(&event.content.body);
        if let Some(fields) = body.as_object_mut() {
            if fields.remove("roles").is_some() {
                fields.insert("lanes".to_string(), vec!["default"].into());
            }
            fields.remove("target");
            if matches!(event.content.body, EventBody::TaskCreated(_)) {
                fields.insert("lane".to_string(), Value::Null);
            }
        }
        body
    }

    /// The line `wf export` of version 5 writes for `event`, its body as `change` leaves it.
    fn exported_v5(event: &Event, change: impl FnOnce(&mut Value)) -> ExportedEvent {
        let mut content = serde_json::to_value(&event.content).unwrap();
        content["v"] = 5.into();
        let mut body = payload_v5(event);
        change(&mut body);
        content["body"] = body;
        ExportedEvent {
            id: event.id(),
            kind: event.content.body.name().to_string(),
            content,
        }
    }

    /// The body of `event` as versions 2, 3 and 4 showed it: a task is created in no bundle and
    /// without dependencies.
    fn payload_v4(event: &Event) -> Value {
        let mut body = payload_v5(event);
        if let (EventBody::TaskCreated(created), Some(fields)) =
            (&event.content.body, body.as_object_mut())
        {
            assert!(created.bundle.is_none() && created.depends_on.is_empty());
            fields.remove("bundle").unwrap();
            fields.remove("depends_on").unwrap();
        }
        body
    }

    /// The line `wf export` of version 4 writes for `event`.
    fn exported_v4(event: &Event) -> ExportedEvent {
        let mut content = serde_json::to_value(&event.content).unwrap();
        content["v"] = 4.into();
        content["body"] = payload_v4(event);
        ExportedEvent {
            id: event.id(),
            kind: event.content.body.name().to_string(),
            content,
        }
    }

    /// The line `wf export` of version 3 writes for `event`: as version 4 does, but with no
    /// `background_limit` in an agent's autonomy.
    fn exported_v3(event: &Event) -> ExportedEvent {
        let mut content = serde_json::to_value(&event.content).unwrap();
        content["v"] = 3.into();
        let mut body = payload_v4(event);
        if let Some(autonomy) = body.get_mut("autonomy").and_then(Value::as_object_mut) {
            autonomy.remove("background_limit").unwrap();
        }
        content["body"] = body;
        ExportedEvent {
            id: event.id(),
            kind: event.content.body.name().to_string(),
            content,
        }
    }

    fn export(fixture: &Fixture, events: &[Event]) -> Export {
        let lines = std::iter::once(&fixture.genesis)
            .chain(events)
            .map(exported)
            .collect();
        Export::read(lines).unwrap()
    }

    #[test]
    fn the_events_of_every_device_are_signed_by_this_one_and_the_items_kept() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        let first = fixture.apply(&mut state, 1, 2_000, create("First"));
        let reference = format!("after #{}", &TaskId::from(first.id()).to_string()[..6]);
        let second = fixture.apply(&mut state, 0, 3_000, create_with_body("Second", &reference));
        let said = fixture.apply(
            &mut state,
            1,
            4_000,
            comment(crate::id::TaskId::from(first.id()), "hi"),
        );
        let profile = fixture.apply(
            &mut state,
            1,
            5_000,
            EventBody::DeviceProfile(DeviceProfile {
                name: "desktop".into(),
                hardware: "test".into(),
                agents: Default::default(),
                max_sessions: 1,
            }),
        );
        let export = export(&fixture, &[first.clone(), second, said.clone(), profile]);
        assert_eq!(export.workforce().unwrap(), fixture.workforce());

        let resigned = export
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        assert_ne!(resigned.workforce, fixture.workforce());
        assert!(
            resigned
                .events
                .iter()
                .all(|event| event.content.author == fixture.devices[0].key())
        );
        assert_eq!(resigned.dropped.get("DeviceProfile"), Some(&1));
        let mut state = State::new();
        for event in &resigned.events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let new_first = resigned.item(first.id().into()).unwrap();
        assert_eq!(state.task(new_first).unwrap().title(), "First");
        let new_comment = resigned.comment(said.id().into()).unwrap();
        assert!(state.tasks().any(|item| match item {
            crate::item::TaskEntry::Live(item) => item.item().comments().contains_key(&new_comment),
            crate::item::TaskEntry::Archived(_) => false,
        }));
        let written = state
            .tasks()
            .find(|item| item.title() == "Second")
            .map(|item| match item {
                crate::item::TaskEntry::Live(item) => item.body().render(),
                crate::item::TaskEntry::Archived(_) => String::new(),
            })
            .unwrap();
        assert_eq!(written, format!("after #{}", &new_first.to_string()[..6]));
    }

    #[test]
    fn an_export_of_version_three_keeps_tasks_bundles_and_agents() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let agent = fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        let bundle = fixture.apply(
            &mut state,
            0,
            3_000,
            create_bundle("Release", crate::item::BundleState::Open),
        );
        let task = fixture.apply(&mut state, 0, 4_000, create("First"));
        let put = fixture.apply(
            &mut state,
            0,
            5_000,
            put_in_bundle(task.id().into(), Some(bundle.id().into())),
        );
        let lines = [&fixture.genesis, &agent, &bundle, &task, &put]
            .into_iter()
            .map(exported_v3)
            .collect();
        let resigned = Export::read(lines)
            .unwrap()
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        let mut state = State::new();
        for event in &resigned.events {
            assert_eq!(event.content.v, EVENT_VERSION);
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let new_bundle = resigned.event(bundle.id()).unwrap();
        assert_eq!(
            by_title(&state, "First").bundle().map(EventId::from),
            Some(new_bundle)
        );
        let (_, coder) = state.agents().next().unwrap();
        assert_eq!(
            coder.autonomy.background_limit,
            crate::autonomy::Autonomy::default().background_limit
        );
    }

    #[test]
    fn an_export_of_version_four_keeps_what_was_written_right_after_a_task_was_created() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut written = vec![fixture.genesis.clone()];
        let mut write = |at, body| {
            let event = fixture.apply(&mut state, 0, at, body);
            written.push(event.clone());
            event.id()
        };
        let bundle = write(
            2_000,
            create_bundle("Release", crate::item::BundleState::Draft),
        );
        let first = write(3_000, create("First"));
        let EventBody::TaskCreated(mut created) = create("Second") else {
            unreachable!()
        };
        created.recovery = Some(RecoveryLevelName::new("diagnose").unwrap());
        let second = write(4_000, EventBody::TaskCreated(created));
        write(5_000, put_in_bundle(second.into(), Some(bundle.into())));
        write(
            6_000,
            crate::testing::depends_on(second.into(), first.into()),
        );
        let resigned = Export::read(written.iter().map(exported_v4).collect())
            .unwrap()
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        let mut state = State::new();
        for event in &resigned.events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let second = by_title(&state, "Second");
        assert_eq!(
            second.bundle().map(EventId::from),
            resigned.event(bundle),
            "the bundle"
        );
        assert_eq!(
            second.depends_on().values().copied().collect::<Vec<_>>(),
            [resigned.item(first.into()).unwrap()]
        );
        assert_eq!(second.recovery_level().unwrap().to_string(), "diagnose");
    }

    #[test]
    fn an_export_of_version_five_gives_agents_the_roles_of_their_lanes_and_tasks_none() {
        const POLICY: &str = "# How we work.\n\n[lanes.default]\n\n# Answers blockers.\n\
                              [lanes.supervision]\n[lanes.docs]\n\n# For every task.\n[tasks]\n\
                              lane = \"docs\"\nreview = \"manual\"\nrecovery = \"twice\"\n\n\
                              [[review]]\nname = \"manual\"\nsteps = [\"principal\"]\n\n\
                              [[recovery]]\nname = \"twice\"\nsteps = [\"retry\", \"principal\"]\n";
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut lines = vec![exported_v5(&fixture.genesis, |body| {
            body["statement"]["policy"] = POLICY.into();
        })];
        let mut clock = 2_000;
        let mut write = |body: EventBody, change: &dyn Fn(&mut Value)| {
            clock += 1_000;
            let event = fixture.apply(&mut state, 0, clock, body);
            lines.push(exported_v5(&event, change));
            event.id()
        };
        let agents: [(&str, &[&str], &[AgentRole]); 4] = [
            ("boss", &["supervision"], &[AgentRole::Supervise]),
            (
                "coder",
                &["docs"],
                &[AgentRole::Work, AgentRole::Review, AgentRole::Diagnose],
            ),
            (
                "both",
                &["default", "supervision"],
                &[
                    AgentRole::Work,
                    AgentRole::Review,
                    AgentRole::Supervise,
                    AgentRole::Diagnose,
                ],
            ),
            ("reviewer", &[], &[AgentRole::Review, AgentRole::Diagnose]),
        ];
        for (name, lanes, _) in agents {
            write(define_agent(name), &|body| body["lanes"] = lanes.into());
        }
        let bundle = write(
            create_bundle("Release", crate::item::BundleState::Open),
            &|_| {},
        );
        let first = write(create("Default"), &|body| body["lane"] = "default".into());
        write(create("Docs"), &|body| body["lane"] = "docs".into());
        let placed = write(
            crate::testing::create_placed("Placed", Some(bundle.into()), &[first.into()]),
            &|_| {},
        );
        let back = write(create("Back"), &|body| body["lane"] = "default".into());
        let retitle = |task: EventId, title: &str| {
            crate::testing::edit(task.into(), Change::Title(title.to_string()))
        };
        let lane_only = write(retitle(back, "Back"), &|body| {
            body["changes"] = serde_json::json!([{ "Lane": null }]);
        });
        write(retitle(placed, "Placed again"), &|body| {
            let title = body["changes"][0].clone();
            body["changes"] = serde_json::json!([{ "Lane": "default" }, title]);
        });

        let resigned = Export::read(lines)
            .unwrap()
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        let mut state = State::new();
        for event in &resigned.events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }

        for (name, _, roles) in agents {
            let (_, definition) = state
                .agents()
                .find(|(id, _)| id.name.as_str() == name)
                .unwrap();
            assert_eq!(definition.roles.iter().collect::<Vec<_>>(), roles, "{name}");
        }
        let placed = by_title(&state, "Placed again");
        assert_eq!(placed.bundle().map(EventId::from), resigned.event(bundle));
        assert_eq!(placed.depends_on().values().count(), 1);
        assert_eq!(resigned.event(lane_only), None);
        assert_eq!(resigned.dropped.get("TaskEdited (lane)"), Some(&1));
        // Not the one in the lane of `[tasks]`, nor the one put back in it.
        let mut laned: Vec<(TaskId, &str)> = resigned
            .laned
            .iter()
            .map(|laned| (laned.task, laned.lane.as_str()))
            .collect();
        laned.sort();
        let mut expected = [
            (by_title(&state, "Default").id(), "default"),
            (placed.id(), "default"),
        ];
        expected.sort();
        assert_eq!(laned, expected);
        assert_eq!(
            state.policy().unwrap().source,
            "# How we work.\n\n# For every task.\n[tasks]\n\
             review = \"manual\"\nrecovery = \"twice\"\n\n\
             [[review]]\nname = \"manual\"\nsteps = [\"principal\"]\n\n\
             [[recovery]]\nname = \"twice\"\nsteps = [\"retry\", \"principal\"]\n"
        );
    }

    /// The line `wf export` of version 6 writes for `event`: no body names a target.
    fn exported_v6(event: &Event) -> ExportedEvent {
        let mut content = serde_json::to_value(&event.content).unwrap();
        content["v"] = 6.into();
        let mut body = payload(&event.content.body);
        if let Some(fields) = body.as_object_mut() {
            fields.remove("target");
        }
        content["body"] = body;
        ExportedEvent {
            id: event.id(),
            kind: event.content.body.name().to_string(),
            content,
        }
    }

    #[test]
    fn an_export_of_version_six_gives_moves_and_merges_the_target_of_the_policy_in_force() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut lines = vec![exported_v6(&fixture.genesis)];
        let mut clock = 2_000;
        let at = |byte: u8| CommitId::Git(format!("{byte:02x}").repeat(20).parse().unwrap());
        let mut write = |state: &mut State, body| {
            clock += 1_000;
            let event = fixture.apply(state, 0, clock, body);
            lines.push(exported_v6(&event));
            event.id()
        };
        write(&mut state, define_supervisor("boss"));
        let bundle = write(
            &mut state,
            create_bundle("Release", crate::item::BundleState::Open),
        );
        let placed = create_placed("Work", Some(bundle.into()), &[]);
        let task: TaskId = write(&mut state, placed).into();
        let push = write(&mut state, target_moved(at(11), at(10)));
        for (policy_ms, policy) in [
            // One no version could run on changes nothing.
            (7_000, "[merge]\ntarget = 7\n".to_string()),
            (
                8_000,
                crate::policy::DEFAULT_POLICY_TOML
                    .replace("target = \"main\"", "target = \"release\""),
            ),
        ] {
            let policy = fixture.policy_set(&state, 0, policy_ms, &fixture.founder, &policy);
            write(&mut state, policy);
        }
        let merge = write(&mut state, merged_onto(task, commit(), at(12), at(11)));
        write(&mut state, moved(task, TaskState::Done));
        write(&mut state, comment(BundleId::from(bundle), "shipped"));
        write(
            &mut state,
            bundle_moved(bundle.into(), crate::item::BundleState::Done),
        );
        write(&mut state, archive(BundleId::from(bundle)));

        let resigned = Export::read(lines)
            .unwrap()
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        let mut state = State::new();
        for event in &resigned.events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let tip = |target: &str| {
            let tip = state.target_tip(&branch(target)).unwrap();
            (tip.event(), tip.commit)
        };
        assert_eq!(tip("main"), (resigned.event(push).unwrap(), at(11)));
        assert_eq!(tip("release"), (resigned.event(merge).unwrap(), at(12)));
        let work = by_title(&state, "Work");
        assert_eq!(work.latest_merge().unwrap().target, branch("release"));
        assert_eq!(work.own_target(), None);
        let new_bundle = BundleId::from(resigned.event(bundle).unwrap());
        assert_eq!(work.bundle(), Some(new_bundle));
        let release = state.bundle(new_bundle).unwrap();
        assert_eq!(release.target(), None);
        assert_eq!(release.state(), crate::item::BundleState::Done);
        assert_eq!(release.item().comments().len(), 1);
        assert!(release.item().archived_at().is_some());
        let (_, boss) = state.agents().next().unwrap();
        assert_eq!(
            boss.roles.iter().collect::<Vec<_>>(),
            [AgentRole::Supervise],
            "the roles an agent has since version 6"
        );
    }

    #[test]
    fn the_comparison_refuses_an_agent_that_differs() {
        let fixture = Fixture::new(1);
        let mut old = fixture.state();
        let mut new = old.clone();
        fixture.apply(&mut old, 0, 2_000, define_agent("coder"));
        fixture.apply(
            &mut new,
            0,
            2_000,
            crate::testing::define_supervisor("coder"),
        );
        let error = compare(&old, &new, &BTreeMap::new(), &[]).unwrap_err();
        assert!(matches!(error, ResignError::Mismatch(_)), "{error}");
    }

    #[test]
    fn the_comparison_names_what_differs_of_a_bundle_or_of_the_place_of_a_task() {
        use crate::item::BundleState;
        let fixture = Fixture::new(1);
        let mut old = fixture.state();
        let mut write = |at, body| fixture.apply(&mut old, 0, at, body).id();
        let bundle = BundleId::from(write(2_000, create_bundle("Release", BundleState::Open)));
        let other = BundleId::from(write(3_000, create_bundle("Later", BundleState::Open)));
        let task = TaskId::from(write(4_000, create_placed("Work", Some(bundle), &[])));
        let compared = |body| {
            let mut new = old.clone();
            let id = fixture.apply(&mut new, 0, 30_000, body).id();
            (id, compare(&old, &new, &BTreeMap::new(), &[]))
        };
        let of_bundle = |change| edit_bundle(bundle, change);
        for (field, body) in [
            ("title", of_bundle(BundleChange::Title("Other".into()))),
            ("body", of_bundle(BundleChange::Body("Other".into()))),
            (
                "priority",
                of_bundle(BundleChange::Priority(Some(Priority::P0))),
            ),
            (
                "target",
                of_bundle(BundleChange::Target(Some(branch("release")))),
            ),
            ("state", bundle_moved(bundle, BundleState::Done)),
            ("comments", comment(bundle, "more")),
            ("archived", archive(bundle)),
        ] {
            let error = compared(body).1.unwrap_err().to_string();
            let named = format!("the {field} of bundle {bundle} is ");
            assert!(error.contains(&named), "{field}: {error}");
        }
        for (field, body) in [
            ("bundle", put_in_bundle(task, Some(other))),
            ("bundle", put_in_bundle(task, None)),
            (
                "target",
                edit(task, Change::Target(Some(branch("release")))),
            ),
        ] {
            let error = compared(body).1.unwrap_err().to_string();
            let named = format!("the {field} of task {task} is ");
            assert!(error.contains(&named), "{field}: {error}");
        }

        let (added, result) = compared(create_bundle("More", BundleState::Open));
        let added = BundleId::from(added);
        let error = result.unwrap_err().to_string();
        let named = format!("bundle {added} is not in the export");
        assert!(error.contains(&named), "{error}");
        let empty = fixture.state();
        let mut only_bundle = empty.clone();
        let lost = fixture.apply(
            &mut only_bundle,
            0,
            2_000,
            create_bundle("Release", BundleState::Open),
        );
        let error = compare(&only_bundle, &empty, &BTreeMap::new(), &[])
            .unwrap_err()
            .to_string();
        let named = format!("bundle {} is missing", BundleId::from(lost.id()));
        assert!(error.contains(&named), "{error}");
    }

    fn commit() -> CommitId {
        CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap())
    }

    /// A workforce with a work session of device 0 on the active task "Work" and, on device
    /// `reviewer`, a review session of "Reviewed", which is in review. Neither has ended. Returns
    /// the events after the genesis and the two sessions.
    fn with_open_sessions(
        fixture: &Fixture,
        state: &mut State,
        reviewer: usize,
    ) -> (Vec<Event>, [SessionId; 2]) {
        let mut events = Vec::new();
        let mut write = |device, body| {
            let at = 2_000 + 1_000 * events.len() as u64;
            let event = fixture.apply(state, device, at, body);
            events.push(event.clone());
            event.id()
        };
        write(0, define_agent("coder"));
        let task = write(0, create("Work")).into();
        let reviewed = write(0, create("Reviewed")).into();
        write(0, moved(reviewed, TaskState::Review));
        let work = write(0, start_session("coder", task)).into();
        write(0, moved(task, TaskState::Active));
        let review = write(reviewer, start_review("coder", reviewed, commit())).into();
        (events, [work, review])
    }

    #[test]
    fn sessions_that_have_not_ended_end_interrupted_and_their_work_is_open_again() {
        let fixture = Fixture::new(1);
        let (events, [work, review]) = with_open_sessions(&fixture, &mut fixture.state(), 0);
        let export = export(&fixture, &events);
        assert_eq!(
            export
                .open_sessions()
                .iter()
                .map(|session| session.id)
                .collect::<Vec<_>>(),
            [work, review]
        );
        let ending = EndSessions {
            // A clock behind the log's does not put the ends before what they end.
            now_ms: 1,
            heads: BTreeMap::from([(work, commit())]),
            ..ending()
        };
        let resigned = export
            .resign(&fixture.devices[0], &fixture.founder, &ending)
            .unwrap();

        let mut state = State::new();
        for event in &resigned.events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        assert_eq!(state.live_sessions().count(), 0);
        for (old, head) in [(work, Some(commit())), (review, None)] {
            let session = state.session(resigned.session(old).unwrap()).unwrap();
            assert_eq!(session.ended().unwrap().reason, EndReason::Interrupted);
            assert_eq!(session.head(), head);
        }
        assert_eq!(by_title(&state, "Work").state(), TaskState::Open);
        assert_eq!(by_title(&state, "Reviewed").state(), TaskState::Review);
        assert_eq!(
            resigned
                .ended
                .iter()
                .map(|ended| (ended.old, ended.head))
                .collect::<Vec<_>>(),
            [(work, Some(commit())), (review, None)]
        );
    }

    #[test]
    fn a_session_of_another_device_ends_only_once_the_principal_says_its_daemon_is_stopped() {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        let (mut events, [_, review]) = with_open_sessions(&fixture, &mut state, 1);
        events.push(fixture.apply(
            &mut state,
            1,
            20_000,
            EventBody::DeviceProfile(DeviceProfile {
                name: "desktop".into(),
                hardware: "test".into(),
                agents: Default::default(),
                max_sessions: 1,
            }),
        ));
        let export = export(&fixture, &events);
        let resign = |other_devices| {
            let ending = EndSessions {
                other_devices,
                ..ending()
            };
            export.resign(&fixture.devices[0], &fixture.founder, &ending)
        };

        let error = resign(OtherDevices::MayRun).err().unwrap();
        let ResignError::SessionsElsewhere(sessions) = &error else {
            panic!("{error}");
        };
        assert_eq!(*sessions, [format!("{} on desktop", review.short())]);

        let resigned = resign(OtherDevices::Stopped).unwrap();
        assert_eq!(resigned.ended.len(), 2);
    }

    #[test]
    fn the_comparison_expects_only_what_the_ends_of_open_sessions_change() {
        let fixture = Fixture::new(1);
        let mut old = fixture.state();
        let (_, [work, _]) = with_open_sessions(&fixture, &mut old, 0);
        let task = by_title(&old, "Work").id();
        let ended = [EndedSession {
            old: work,
            new: work,
            task,
            head: Some(commit()),
        }];
        let after = |bodies: Vec<EventBody>| {
            let mut new = old.clone();
            for body in bodies {
                fixture.apply(&mut new, 0, 30_000, body);
            }
            compare(&old, &new, &BTreeMap::new(), &ended)
        };
        let reopened = || moved(task, TaskState::Open);
        let end = |reason| end_session_at(work, reason, commit());

        after(vec![reopened(), end(EndReason::Interrupted)]).unwrap();
        let other_head = CommitId::Git("ff112233445566778899aabbccddeeff00112233".parse().unwrap());
        for (difference, bodies) in [
            ("the task stays active", vec![end(EndReason::Interrupted)]),
            (
                "the task is done",
                vec![moved(task, TaskState::Done), end(EndReason::Interrupted)],
            ),
            ("another reason", vec![reopened(), end(EndReason::Failed)]),
            (
                "another head",
                vec![
                    reopened(),
                    end_session_at(work, EndReason::Interrupted, other_head),
                ],
            ),
            ("the session stays open", vec![reopened()]),
            (
                "a comment more",
                vec![
                    reopened(),
                    end(EndReason::Interrupted),
                    comment(task, "more"),
                ],
            ),
        ] {
            assert!(
                matches!(after(bodies), Err(ResignError::Mismatch(_))),
                "{difference}"
            );
        }
    }

    #[test]
    fn the_events_of_another_principal_are_refused() {
        let fixture = Fixture::new(1);
        let state = fixture.state();
        let created = state
            .builder(
                fixture.member_device.key(),
                Actor::Principal(fixture.member.key()),
                2_000,
            )
            .unwrap()
            .sign(&fixture.member_device, create("Theirs"))
            .unwrap();
        let error = export(&fixture, &[created])
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .err()
            .unwrap();
        assert!(
            matches!(error, ResignError::OtherPrincipal { .. }),
            "{error}"
        );
    }

    #[test]
    fn only_the_founder_signs_again() {
        let fixture = Fixture::new(1);
        let error = export(&fixture, &[])
            .resign(&fixture.devices[0], &fixture.member, &ending())
            .err()
            .unwrap();
        assert!(matches!(error, ResignError::NotFounder(_)), "{error}");
    }

    /// What `wf export` of version 2 wrote for a workforce of one device, founded by the
    /// `@ada` of [`Fixture`], on the policy the workforce this item was written in ran on: a task
    /// that another depends on, with a reference to it in its body; a draft, which depends on a
    /// decision; a decision superseded by another, then done; a distill; a session, ended.
    const EXPORT_OF_VERSION_TWO: &str = include_str!("resign/export-v2.jsonl");

    fn by_title<'a>(state: &'a State, title: &str) -> &'a crate::item::Task {
        state
            .live_tasks()
            .find(|item| item.title() == title)
            .unwrap_or_else(|| panic!("no item {title}"))
    }

    #[test]
    fn an_export_of_version_two_becomes_tasks_without_types_or_supersedes() {
        let lines = EXPORT_OF_VERSION_TWO
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let export = Export::read(lines).unwrap();
        let fixture = Fixture::new(1);
        let resigned = export
            .resign(&fixture.devices[0], &fixture.founder, &ending())
            .unwrap();
        assert_eq!(resigned.dropped.get("ItemLinked (supersedes)"), Some(&1));
        let mut state = State::new();
        for event in &resigned.events {
            assert_eq!(event.content.v, EVENT_VERSION);
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }

        let states: BTreeMap<&str, TaskState> = state
            .live_tasks()
            .map(|item| (item.title(), item.state()))
            .collect();
        assert_eq!(
            states,
            BTreeMap::from([
                ("First", TaskState::Done),
                ("Second", TaskState::Open),
                ("Draft", TaskState::Draft),
                ("Old decision", TaskState::Done),
                ("New decision", TaskState::Review),
                ("Distill", TaskState::Open),
            ])
        );
        let first = by_title(&state, "First");
        let second = by_title(&state, "Second");
        assert_eq!(
            second.depends_on().values().collect::<Vec<_>>(),
            [&first.id()]
        );
        assert_eq!(
            second.body().render(),
            format!("after #{}\n\n- [ ] one step", &first.id().to_string()[..6])
        );
        assert_eq!(
            resigned.laned,
            [LanedTask {
                task: second.id(),
                lane: "meta".to_string()
            }]
        );
        assert_eq!(
            second.review_level().map(ReviewLevelName::as_str),
            Some("light")
        );
        assert_eq!(second.labels().values().count(), 1);
        assert_eq!(second.requires().values().count(), 1);
        let decision = by_title(&state, "New decision").id();
        assert_eq!(
            by_title(&state, "Draft")
                .depends_on()
                .values()
                .collect::<Vec<_>>(),
            [&decision]
        );

        // The task type reviewed nothing and named no recovery level, so the principal decided
        // after the first attempt: the policy says so without types.
        let policy = &state.policy().unwrap().policy;
        assert_eq!(policy.tasks.review.as_str(), "none");
        assert_eq!(policy.tasks.recovery.as_str(), "none");
        assert_eq!(
            policy.recovery_level(&policy.tasks.recovery).unwrap().steps,
            [RecoveryStep::Principal]
        );
        assert!(!first.needs_review(policy));
    }

    #[test]
    fn a_policy_with_types_names_the_levels_of_its_task_type() {
        let old = "[lanes.default]\n[lanes.supervision]\n\n\
                   [[review]]\nname = \"manual\"\nsteps = [\"principal\"]\n\n\
                   [[recovery]]\nname = \"twice\"\nsteps = [\"retry\", \"principal\"]\n\n\
                   # A type lists the states it uses.\n\
                   [types.task]\nlane = \"default\"\nreview = \"manual\"\nrecovery = \"twice\"\n\
                   initial = \"open\"\nstates = [\"open\"]\n";
        let new = policy_in_current_form(old).unwrap();
        assert!(
            !new.contains("types") && !new.contains("A type lists"),
            "{new}"
        );
        let policy = Policy::parse(&new).unwrap();
        assert_eq!(policy.tasks.review.as_str(), "manual");
        assert_eq!(policy.tasks.recovery.as_str(), "twice");
        assert_eq!(policy.recovery.len(), 1);
        assert_eq!(policy_in_current_form(&new).unwrap(), new);
    }
}
