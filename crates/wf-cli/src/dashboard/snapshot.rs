//! What the dashboard shows at one refresh, taken from the workspace.

use std::collections::{BTreeSet, HashMap, HashSet};

use wf_core::event::{Event, EventBody};
use wf_core::graph::{DependencyGraph, Readiness};
use wf_core::id::{BundleId, CommentId, EventId, HashId, ItemId, SessionId, TaskId};
use wf_core::identity::{Actor, AgentId, DeviceKey, PrincipalKey, Role};
use wf_core::inbox::{InboxKind, PrincipalReviewReason, Stale, Waiting as InboxWaiting};
use wf_core::item::{TaskEntry, TaskState};
use wf_core::policy::BranchName;
use wf_core::resolve::MentionTarget;
use wf_core::search::{Query, SearchScope, search};
use wf_core::session::CommentSnapshot;
use wf_core::session::{CommitId, Session};
use wf_core::state::State;
use wf_core::stats::{AgentStats, ProjectStats};
use wf_daemon::proto::HeldPermission;

use super::app::{Request, Scroll};
use super::diff::{LineComment, PostedComment};
use crate::cli::{TaskGrouping, TaskOrder};
use crate::commands::sorted_views;
use crate::devices::MemberRemovalView;
use crate::rendered::RenderedText;
use crate::transcript::{Format, WideTables};
use crate::view::{BundleSummary, Flag, TaskGroup, TaskRefView};
use crate::{render, view};

/// Everything the dashboard draws besides transcripts, as plain data: the loop takes one at each
/// refresh, and tests build them by hand.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub name: String,
    /// Milliseconds since the Unix epoch, when the snapshot was taken.
    pub now_ms: u64,
    pub counts: Counts,
    /// What waits on the principal, as `wf inbox` lists it, but for the mentions.
    pub waiting: Vec<InboxEntry>,
    /// The comments that mention a principal and that no principal has answered or read, the
    /// item changed last first and the oldest first on each.
    pub mentions: Vec<MentionEntry>,
    /// The live sessions, the newest first.
    pub working: Vec<SessionInfo>,
    /// The items whose approved work is in the merge of the daemon, in the order they are merged.
    pub merging: Vec<MergingEntry>,
    /// What `wf status` flags.
    pub flagged: Vec<Flag>,
    /// The other devices, with whether each is there.
    pub devices: Vec<view::DeviceStatus>,
    /// The members with what each may do, the founder first; empty while there is only one.
    pub members: Vec<MemberRow>,
    /// The holds on the workforce or this device that stand, the oldest first.
    pub holds: Vec<view::HoldView>,
    /// What waits for a commit that has not arrived from another device, one line each.
    pub awaiting_commits: Vec<String>,
    /// How the target branch of the principal's checkout differs from wf's, if it does.
    pub checkout_targets: Vec<view::CheckoutTarget>,
    /// What the detail on screen shows.
    pub in_view: Option<InView>,
    /// The live items in groups, when the Tasks tab is on screen.
    pub items: Vec<TaskGroup>,
    /// The bundles the Tasks tab lists while it groups by bundle: the live ones as `wf bundle
    /// list` orders them, then the archived ones a listed task is still in.
    pub bundles: Vec<BundleSummary>,
    /// The agents, when the Agents tab is on screen.
    pub agents: Vec<AgentInfo>,
    /// Every agent as the rows and the breadcrumb name it ([`view::agent_name`]).
    pub agent_names: HashMap<AgentId, String>,
    /// How the workforce is doing, when the Agents tab is on screen.
    pub stats: ProjectStats,
    pub links: Links,
}

/// What the ids and names written in the text on screen point at, by how they are written.
#[derive(Clone, Debug, Default)]
pub struct Links {
    /// Every item, by its short id: `k3f9ab`.
    pub items: HashMap<String, TaskId>,
    /// The comments of every live item, by the item and the comment's short id: `k3f9`.
    pub comments: HashSet<(TaskId, String)>,
    /// The comments that show the work at a snapshot ([`State::comment_snapshot`]), the same way.
    pub with_work: HashMap<(TaskId, String), CommentId>,
    /// Every agent, by its label: `@ada/grace`.
    pub agents: HashMap<String, AgentId>,
    /// Every session, by its label: `@ada/grace/s4k2ab`.
    pub sessions: HashMap<String, SessionId>,
}

impl Links {
    fn take(state: &State) -> Self {
        Links {
            items: state
                .tasks()
                .map(|item| (item.id().short(), item.id()))
                .collect(),
            comments: state
                .live_tasks()
                .flat_map(|item| {
                    item.item()
                        .comments()
                        .keys()
                        .map(|comment| (item.id(), comment.short()))
                })
                .collect(),
            with_work: state
                .live_tasks()
                .flat_map(|item| {
                    item.item()
                        .comments()
                        .keys()
                        .filter(|comment| state.comment_snapshot(item.id(), **comment).is_some())
                        .map(|comment| ((item.id(), comment.short()), *comment))
                })
                .collect(),
            agents: state
                .agents()
                .map(|(id, _)| {
                    let label = view::mention_label(state, &MentionTarget::Agent(id.clone()));
                    (label, id.clone())
                })
                .collect(),
            sessions: state
                .sessions()
                .map(|session| (state.actor_label(&session.actor()), session.id()))
                .collect(),
        }
    }
}

/// How many sessions of an agent that ended are listed under it.
const ENDED_SESSIONS: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentInfo {
    pub id: AgentId,
    pub view: view::AgentView,
    /// How many sessions this machine runs of it at once; `None` when it does not run it.
    pub capacity: Option<u32>,
    pub stats: AgentStats,
    /// Its live sessions, then the latest that ended.
    pub sessions: Vec<SessionInfo>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// Those that work: a parked one is not among them.
    pub live_sessions: usize,
    pub parked_sessions: usize,
    /// The items that aren't archived, which the Tasks tab lists before a filter narrows them.
    pub live_items: usize,
    pub open_items: usize,
    pub blocked_items: usize,
    pub devices: usize,
}

/// An item whose approved work is in the merge, and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergingEntry {
    pub item: TaskRefView,
    pub merging: view::MergingView,
}

impl MergingEntry {
    /// Its pull request, while it is open at the origin.
    pub fn at_origin(&self) -> Option<&view::PullRequestView> {
        match &self.merging {
            view::MergingView::AtOrigin(pull_request) => Some(pull_request),
            view::MergingView::Queued { .. }
            | view::MergingView::Merging
            | view::MergingView::AwaitingChecks { .. }
            | view::MergingView::Checking { .. }
            | view::MergingView::CheckingTarget { .. } => None,
        }
    }
}

/// One thing that waits on the principal, with what it takes to answer it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxEntry {
    /// A session of this machine asks to do something.
    Permission {
        session: SessionId,
        /// When it asked, which tells two requests of a session apart.
        since_ms: u64,
        agent: String,
        item: Option<TaskRefView>,
        what: String,
    },
    Blocker {
        item: TaskRefView,
        comment: CommentId,
        by: String,
        text: String,
    },
    Review {
        item: TaskRefView,
        commit: Option<CommitId>,
        /// The branch stopped merging into the target after the review was offered.
        stale: Option<Stale>,
        reason: PrincipalReviewReason,
    },
    /// A pull request that waits for the principal at the origin: opened in the browser.
    AtOrigin {
        item: TaskRefView,
        pull_request: view::PullRequestView,
    },
    /// A draft of an agent, for the principal to release, drop or mark read.
    Draft { item: RowItem, what: String },
    /// A merge or a recovery step: answered with commands for now.
    Notice {
        item: TaskRefView,
        kind: InboxKind,
        what: String,
    },
    /// Something wrong with the machine: what it is and what the principal does about it.
    MachineFault {
        title: String,
        notice: wf_daemon::FaultNotice,
    },
    /// A push of the principal that lost a fork of the target, and what to do about it.
    LostPush {
        commit: CommitId,
        title: String,
        what: String,
    },
    /// The target branch shares no history with the tip of the log, and what to do about it.
    UnrelatedTarget {
        branch: CommitId,
        title: String,
        what: String,
    },
    /// The target of a task is not there, and what to do about it.
    MissingTarget {
        target: BranchName,
        title: String,
        what: String,
    },
    /// The target of the origin was rewritten, and what to do about it.
    RewrittenOrigin {
        origin: CommitId,
        title: String,
        what: String,
    },
}

/// A comment that mentions a principal, who has not answered it or marked it read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionEntry {
    pub item: RowItem,
    pub comment: CommentId,
    pub by: String,
    pub text: String,
}

/// The item a row is about, where it can be of either kind: a task, or a bundle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowItem {
    Task(TaskRefView),
    Bundle(view::BundleRefView),
}

impl RowItem {
    pub fn id(&self) -> ItemId {
        match self {
            RowItem::Task(task) => task.id.into(),
            RowItem::Bundle(bundle) => bundle.id.into(),
        }
    }

    /// The task, if it is one.
    pub fn task(&self) -> Option<&TaskRefView> {
        match self {
            RowItem::Task(task) => Some(task),
            RowItem::Bundle(_) => None,
        }
    }

    /// The detail that opens the item.
    pub fn detail(&self) -> Detail {
        match self {
            RowItem::Task(task) => Detail::Task(task.id),
            RowItem::Bundle(bundle) => Detail::Bundle(bundle.id),
        }
    }
}

/// What tells an entry that waits apart from the others, across refreshes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxKey {
    Permission {
        session: SessionId,
        since_ms: u64,
    },
    Blocker(CommentId),
    Task {
        item: TaskId,
        kind: InboxKind,
    },
    Draft(ItemId),
    /// The title tells machine faults apart: the machine has one of each.
    MachineFault(String),
    LostPush(CommitId),
    UnrelatedTarget(CommitId),
    MissingTarget(BranchName),
    RewrittenOrigin(CommitId),
}

impl InboxEntry {
    pub fn key(&self) -> InboxKey {
        match self {
            InboxEntry::Permission {
                session, since_ms, ..
            } => InboxKey::Permission {
                session: *session,
                since_ms: *since_ms,
            },
            InboxEntry::Blocker { comment, .. } => InboxKey::Blocker(*comment),
            InboxEntry::Review { item, .. } => InboxKey::Task {
                item: item.id,
                kind: InboxKind::PrincipalReview,
            },
            InboxEntry::Draft { item, .. } => InboxKey::Draft(item.id()),
            InboxEntry::Notice { item, kind, .. } => InboxKey::Task {
                item: item.id,
                kind: *kind,
            },
            InboxEntry::AtOrigin { item, .. } => InboxKey::Task {
                item: item.id,
                kind: InboxKind::AtOrigin,
            },
            InboxEntry::MachineFault { title, .. } => InboxKey::MachineFault(title.clone()),
            InboxEntry::LostPush { commit, .. } => InboxKey::LostPush(*commit),
            InboxEntry::UnrelatedTarget { branch, .. } => InboxKey::UnrelatedTarget(*branch),
            InboxEntry::MissingTarget { target, .. } => InboxKey::MissingTarget(target.clone()),
            InboxEntry::RewrittenOrigin { origin, .. } => InboxKey::RewrittenOrigin(*origin),
        }
    }
}

/// Where a session runs, which tells whether its transcript can be read here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Here,
    /// On another device, named.
    Elsewhere(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub view: view::SessionView,
    /// Its agent as the rows name it ([`view::agent_name`]), where the view has the label.
    pub agent_name: String,
    pub place: Place,
}

impl std::ops::Deref for SessionInfo {
    type Target = view::SessionView;

    fn deref(&self) -> &view::SessionView {
        &self.view
    }
}

/// What the detail on screen shows, besides a transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InView {
    /// The definition of an agent and how it is doing.
    Agent { id: AgentId, text: RenderedText },
    /// The item as `wf task show` prints it.
    Task {
        id: TaskId,
        text: RenderedText,
        /// The session `enter` opens: the live one, else the latest.
        session: Option<SessionId>,
    },
    /// The bundle as `wf bundle show` prints it.
    Bundle { id: BundleId, text: RenderedText },
    /// Boxed, as a session is several times larger than what the other variants hold.
    Session {
        info: Box<SessionInfo>,
        /// Once it ended, the session its item went on in: the one that took over its claim
        /// when it ended `LeaseExpired`, `DeviceRemoved` or `Outclaimed` ([`State::taken_over_by`]), else the one
        /// `enter` opens from the item now, when that is another: the live one, else the latest.
        successor: Option<Box<SessionInfo>>,
    },
    /// What a diff shows besides the diff, which the loop reads from git: the comments on its
    /// lines in the log.
    Diff {
        id: TaskId,
        comments: Vec<PostedComment>,
    },
    /// What the work at a comment is: the comment, who wrote it, and which snapshot it shows.
    WorkAt {
        item: TaskId,
        comment: CommentId,
        title: String,
    },
    /// A flag that is not about an item, in the notice box of an item.
    Flag { flag: Flag, text: RenderedText },
}

impl InView {
    /// Whether this is what `detail` shows.
    pub fn is_of(&self, detail: &Detail) -> bool {
        match (self, detail) {
            (Self::Task { id, .. }, Detail::Task(wanted)) => id == wanted,
            (Self::Bundle { id, .. }, Detail::Bundle(wanted)) => id == wanted,
            (Self::Session { info, .. }, Detail::Session(wanted)) => info.view.id == *wanted,
            (Self::Diff { id, .. }, Detail::Diff(wanted)) => id == wanted,
            (
                Self::WorkAt { item, comment, .. },
                Detail::WorkAt {
                    item: wanted,
                    comment: wanted_comment,
                },
            ) => item == wanted && comment == wanted_comment,
            (Self::Agent { id, .. }, Detail::Agent(wanted)) => id == wanted,
            (Self::Flag { flag, .. }, Detail::Flag(wanted)) => flag == wanted,
            (
                Self::Task { .. }
                | Self::Bundle { .. }
                | Self::Session { .. }
                | Self::Diff { .. }
                | Self::WorkAt { .. }
                | Self::Agent { .. }
                | Self::Flag { .. },
                _,
            ) => false,
        }
    }
}

/// What the dashboard asks the workspace about, besides what it always shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Wanted {
    pub detail: Option<Detail>,
    /// The list of the tab on screen, when that is one the workspace is asked to read.
    pub listing: Option<Listing>,
}

/// A list read from the workspace for the tab on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listing {
    /// The items, listed so.
    Tasks(TaskListing),
    /// The agents and the stats.
    Agents,
}

/// How the items are listed: `wf task list --group-by --sort`, or `wf task search` when there
/// is something to search for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskListing {
    pub grouping: TaskGrouping,
    pub order: TaskOrder,
    /// Only the items with all of its words are listed.
    pub search: Option<Query>,
}

/// What a detail shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detail {
    Task(TaskId),
    Bundle(BundleId),
    Session(SessionId),
    /// The work of an item against its target, read from git by the loop rather than taken
    /// with the snapshot.
    Diff(TaskId),
    /// The work of an item at the snapshot a comment shows (SPEC §10), asked of the device of its
    /// session by the loop.
    WorkAt {
        item: TaskId,
        comment: CommentId,
    },
    Agent(AgentId),
    /// A flag of `wf status` that is not about an item.
    Flag(Flag),
}

/// What a snapshot or a detail is taken from.
pub struct Sources<'a> {
    pub state: &'a State,
    /// The dependencies of `state`, built once for everything taken from it.
    pub graph: &'a DependencyGraph,
    /// [`State::inbox`], taken once for everything taken from it.
    pub inbox: &'a [wf_core::inbox::InboxEntry],
    /// The events of the detail wanted: for an item or its diff, those that can show in the
    /// activity of the item; for an agent, those that defined or removed it; none for another.
    pub detail_events: &'a [Event],
    /// The text of each comment, while the items are searched; empty otherwise.
    pub comment_texts: &'a HashMap<CommentId, String>,
    /// Looks an event up by its id, without going through the log.
    pub event: &'a dyn Fn(EventId) -> Option<Event>,
    pub own: DeviceKey,
    /// What the merge task of the daemon does, as it said.
    pub merges: &'a [wf_daemon::MergeProgress],
    /// What is wrong with the machine, as the daemon said.
    pub machine_faults: &'a wf_daemon::MachineFaults,
    /// Who removed this machine from the workforce, once it knows of it.
    pub removed_by: Option<PrincipalKey>,
    pub now_ms: u64,
    /// How many columns the text of a detail has.
    pub detail_width: u16,
}

impl Snapshot {
    /// Takes all the dashboard shows of the workforce; `held` are the permission requests the
    /// daemon holds, and `presence` what it knows of which devices are there.
    pub fn take(
        sources: &Sources,
        held: &[HeldPermission],
        awaited: &[wf_core::commits::AwaitedCommit],
        presence: Option<&wf_core::claims::Presence>,
        checkout_targets: Vec<view::CheckoutTarget>,
        wanted: Wanted,
    ) -> Self {
        let Sources {
            state,
            graph,
            inbox,
            detail_events: _,
            comment_texts: _,
            event,
            own,
            merges,
            machine_faults,
            removed_by,
            now_ms,
            detail_width: _,
        } = *sources;
        let waiting = waiting(state, inbox, own, event, held, machine_faults, merges);
        let mentions = mentions(state, inbox, own, event);
        let context = view::StatusContext {
            machine_faults,
            merges,
            awaited,
            own: Some(own),
            presence,
            now_ms,
            daemon: true,
            waiting_on_you: waiting.len(),
            refolded: false,
            // Measuring them walks the caches, too slow for every frame.
            caches: None,
            checkout_targets: checkout_targets.clone(),
            inbox,
            removed_by,
            // Asking `gh` is too slow for every frame.
            gh: None,
            untested_nono: None,
        };
        let mut live: Vec<&Session> = state.live_sessions().collect();
        live.sort_by_key(|session| std::cmp::Reverse(session.started()));
        let status = view::status(state, graph, context);
        let flagged = status.flagged;
        let (items, bundles) = match &wanted.listing {
            Some(Listing::Tasks(listing)) => {
                let grouping = listing.grouping;
                let items = task_groups(sources, listing.clone());
                let bundles = match grouping {
                    TaskGrouping::Bundle => listed_bundles(state, &items),
                    TaskGrouping::State
                    | TaskGrouping::Readiness
                    | TaskGrouping::Label
                    | TaskGrouping::Priority => Vec::new(),
                };
                (items, bundles)
            }
            Some(Listing::Agents) | None => (Vec::new(), Vec::new()),
        };
        let devices = status
            .devices
            .into_iter()
            .filter(|device| device.presence != view::DevicePresence::ThisDevice)
            .collect();
        Snapshot {
            name: state.name().unwrap_or("workforce").to_owned(),
            now_ms,
            counts: counts(state, graph),
            waiting,
            mentions,
            working: live
                .into_iter()
                .map(|session| session_info(state, graph, own, session))
                .collect(),
            merging: merging_entries(state, merges, now_ms),
            in_view: wanted
                .detail
                .clone()
                .and_then(|wanted| InView::take(sources, &flagged, wanted)),
            flagged,
            awaiting_commits: view::awaiting_lines(state, awaited),
            devices,
            members: member_rows(state),
            holds: state
                .holds_on(own)
                .map(|hold| view::hold_view(state, hold))
                .collect(),
            checkout_targets,
            agents: match wanted.listing {
                Some(Listing::Agents) => agents(state, graph, own),
                Some(Listing::Tasks(_)) | None => Vec::new(),
            },
            agent_names: state
                .agents()
                .map(|(id, _)| (id.clone(), view::agent_name(state, id, own)))
                .collect(),
            stats: match wanted.listing {
                Some(Listing::Agents) => state.project_stats(now_ms),
                Some(Listing::Tasks(_)) | None => ProjectStats::default(),
            },
            items,
            bundles,
            links: Links::take(state),
        }
    }
}

/// A member on the Now tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberRow {
    /// `@bob`.
    pub label: String,
    pub standing: MemberStanding,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemberStanding {
    Member(Role),
    Removed(MemberRemovalView),
}

fn member_rows(state: &State) -> Vec<MemberRow> {
    let mut members: Vec<(Role, String)> = state
        .members()
        .map(|(principal, member)| (member.role, state.principal_label(principal)))
        .collect();
    members.sort();
    let members = members.into_iter().map(|(role, label)| MemberRow {
        label,
        standing: MemberStanding::Member(role),
    });
    // The removed ones last.
    let former = state
        .former_members()
        .map(|(principal, _, removal)| MemberRow {
            label: state.principal_label(principal),
            standing: MemberStanding::Removed(MemberRemovalView::of(state, removal)),
        });
    let rows: Vec<MemberRow> = members.chain(former).collect();
    if rows.len() < 2 { Vec::new() } else { rows }
}

fn counts(state: &State, graph: &DependencyGraph) -> Counts {
    let sessions = view::session_counts(state, graph);
    let mut counts = Counts {
        live_sessions: sessions.live,
        parked_sessions: sessions.parked,
        devices: state
            .devices()
            .filter(|info| info.removed.is_none())
            .count(),
        ..Counts::default()
    };
    for item in state.live_tasks() {
        counts.live_items += 1;
        if item.state() == TaskState::Open {
            counts.open_items += 1;
        }
        if state.readiness(graph, item) == Some(Readiness::Blocked) {
            counts.blocked_items += 1;
        }
    }
    counts
}

/// `None` for an item that is not a task: the dashboard shows tasks only.
fn item_ref(state: &State, id: impl Into<ItemId>) -> Option<TaskRefView> {
    state
        .task_id(id.into())
        .and_then(|task| state.task(task))
        .map(|task| view::task_ref_view(state, task))
}

fn row_item(state: &State, id: ItemId) -> Option<RowItem> {
    match state.bundle_id(id) {
        Some(bundle) => Some(RowItem::Bundle(view::bundle_ref_view(
            state.bundle(bundle)?,
        ))),
        None => item_ref(state, id).map(RowItem::Task),
    }
}

/// `coder` for an agent of the principal of `own`, `@bob/coder` for one of another member, `@ada`
/// for a principal.
fn who(state: &State, own: DeviceKey, actor: &Actor) -> String {
    match actor {
        Actor::Agent { agent, .. } => view::agent_name(state, agent, own),
        Actor::Principal(_) | Actor::Daemon(_) => state.actor_label(actor),
    }
}

fn waiting(
    state: &State,
    inbox: &[wf_core::inbox::InboxEntry],
    own: DeviceKey,
    event: &dyn Fn(EventId) -> Option<Event>,
    held: &[HeldPermission],
    machine_faults: &wf_daemon::MachineFaults,
    merges: &[wf_daemon::MergeProgress],
) -> Vec<InboxEntry> {
    let mut waiting: Vec<InboxEntry> = held
        .iter()
        .map(|request| {
            let session = state.session(request.session);
            InboxEntry::Permission {
                session: request.session,
                since_ms: request.since_ms,
                agent: session.map_or_else(
                    || "an agent".to_owned(),
                    |session| view::agent_name(state, session.agent(), own),
                ),
                item: session.and_then(|session| item_ref(state, session.task())),
                what: request.what.clone(),
            }
        })
        .collect();
    for entry in inbox {
        if entry.waiting == InboxWaiting::Draft {
            waiting.extend(row_item(state, entry.item).map(|item| InboxEntry::Draft {
                item,
                what: state.what_waits(entry),
            }));
            continue;
        }
        // Any other entry that holds work up is about a task of the state.
        let Some(item) = item_ref(state, entry.item) else {
            continue;
        };
        waiting.push(match entry.waiting {
            InboxWaiting::Blocker { comment } => {
                let id = EventId::from(comment);
                let (by, text) = event(id)
                    .map(|event| {
                        // A blocker is a comment; anything else has no text to quote.
                        let text = if let EventBody::Commented(blocker) = &event.content.body {
                            blocker.text.clone()
                        } else {
                            String::new()
                        };
                        (who(state, own, &event.content.actor), text)
                    })
                    .unwrap_or_default();
                InboxEntry::Blocker {
                    item,
                    comment,
                    by,
                    text,
                }
            }
            InboxWaiting::PrincipalReview {
                commit,
                stale,
                reason,
            } => InboxEntry::Review {
                item,
                commit,
                stale,
                reason,
            },
            InboxWaiting::Recovery { .. } => InboxEntry::Notice {
                kind: entry.waiting.kind(),
                what: state.what_waits(entry),
                item,
            },
            // A draft is taken in above. A mention is information, not something that holds work
            // up: listed by `mentions`.
            InboxWaiting::Draft | InboxWaiting::Mention { .. } => continue,
        });
    }
    waiting.extend(
        view::waiting_at_origin(state, merges)
            .into_iter()
            .filter_map(|(item, pull_request)| {
                Some(InboxEntry::AtOrigin {
                    item: item_ref(state, item)?,
                    pull_request,
                })
            }),
    );
    waiting.extend(view::lost_pushes(state, own).iter().map(|push| {
        let notice = wf_daemon::lost_push_notice(state, push);
        InboxEntry::LostPush {
            commit: push.commit,
            title: notice.title,
            what: notice.what,
        }
    }));
    waiting.extend(machine_faults.cannot_merge.iter().filter_map(|failed| {
        Some(InboxEntry::Notice {
            item: item_ref(state, failed.item)?,
            kind: InboxKind::CannotMerge,
            what: wf_daemon::cannot_merge_what(state, failed, merges),
        })
    }));
    waiting.extend(
        wf_daemon::machine_fault_notices(machine_faults)
            .into_iter()
            .map(|(title, notice)| InboxEntry::MachineFault { title, notice }),
    );
    waiting.extend(machine_faults.pushes_not_on_origin.iter().map(|push| {
        let notice = wf_daemon::push_not_on_origin_notice(push);
        InboxEntry::LostPush {
            commit: push.commit,
            title: notice.title,
            what: notice.what,
        }
    }));
    waiting.extend(machine_faults.missing_targets.iter().map(|missing| {
        let notice = wf_daemon::missing_target_notice(state, missing);
        InboxEntry::MissingTarget {
            target: missing.target.clone(),
            title: notice.title,
            what: notice.what,
        }
    }));
    waiting.extend(machine_faults.unrelated_targets.iter().map(|unrelated| {
        let notice = wf_daemon::unrelated_target_notice(state, unrelated);
        InboxEntry::UnrelatedTarget {
            branch: unrelated.branch,
            title: notice.title,
            what: notice.what,
        }
    }));
    waiting.extend(machine_faults.rewritten_origins.iter().map(|rewritten| {
        let notice = wf_daemon::rewritten_origin_notice(state, rewritten);
        InboxEntry::RewrittenOrigin {
            origin: rewritten.origin,
            title: notice.title,
            what: notice.what,
        }
    }));
    waiting
}

/// The items in the merge, as the Now tab lists them: those in the merge of the daemon, then
/// those whose pull request is open at the origin.
fn merging_entries(
    state: &State,
    merges: &[wf_daemon::MergeProgress],
    now_ms: u64,
) -> Vec<MergingEntry> {
    let mut entries: Vec<MergingEntry> = view::merging_views(state, merges, now_ms)
        .into_iter()
        .filter_map(|(item, merging)| {
            Some(MergingEntry {
                item: item_ref(state, item)?,
                merging,
            })
        })
        .collect();
    entries.sort_by_key(|entry| entry.at_origin().is_some());
    entries
}

fn mentions(
    state: &State,
    inbox: &[wf_core::inbox::InboxEntry],
    own: DeviceKey,
    event: &dyn Fn(EventId) -> Option<Event>,
) -> Vec<MentionEntry> {
    inbox
        .iter()
        .filter_map(|entry| {
            let InboxWaiting::Mention { comment } = entry.waiting else {
                return None;
            };
            let item = row_item(state, entry.item)?;
            let (by, text) = event(EventId::from(comment))
                .map(|event| {
                    // A mention is a comment; anything else has no text to quote.
                    let text = if let EventBody::Commented(mention) = &event.content.body {
                        mention.text.clone()
                    } else {
                        String::new()
                    };
                    (who(state, own, &event.content.actor), text)
                })
                .unwrap_or_default();
            Some(MentionEntry {
                item,
                comment,
                by,
                text,
            })
        })
        .collect()
}

fn session_info(
    state: &State,
    graph: &DependencyGraph,
    own: DeviceKey,
    session: &Session,
) -> SessionInfo {
    let place = if session.device() == own {
        Place::Here
    } else {
        Place::Elsewhere(state.device_name(session.device()))
    };
    SessionInfo {
        view: view::session_view(state, graph, session, None),
        agent_name: view::agent_name(state, session.agent(), own),
        place,
    }
}

impl InView {
    /// Takes what `wanted` shows; `flagged` is what `wf status` flags.
    pub fn take(sources: &Sources, flagged: &[Flag], wanted: Detail) -> Option<InView> {
        let Sources {
            state,
            graph,
            inbox,
            detail_events: events,
            comment_texts: _,
            event: _,
            own,
            merges,
            machine_faults,
            now_ms,
            removed_by: _,
            detail_width: width,
        } = *sources;
        match wanted {
            Detail::Task(id) => {
                let item = state.task_including_archived(id)?;
                let mut detail = view::task_detail(state, own, graph, inbox, item, events, now_ms);
                detail.set_merging(view::merging(state, merges, id, now_ms));
                detail.set_cannot_merge(state, machine_faults, merges);
                let text = render::task_detail_for(
                    &detail,
                    Some(usize::from(width).min(100)),
                    Format::Styled(WideTables::Unwrapped),
                );
                let session = task_session(state, id).map(Session::id);
                Some(InView::Task { id, text, session })
            }
            Detail::Bundle(id) => {
                let mut detail = view::bundle_detail(state, own, graph, state.bundle(id)?, events);
                detail.set_cannot_merge(machine_faults);
                Some(InView::Bundle {
                    id,
                    text: render::bundle_detail_for(
                        &detail,
                        Some(usize::from(width).min(100)),
                        Format::Styled(WideTables::Unwrapped),
                    ),
                })
            }
            Detail::Session(id) => {
                let session = state.session(id)?;
                let successor = state
                    .taken_over_by(session)
                    .or_else(|| task_session(state, session.task()))
                    .filter(|successor| !session.is_live() && successor.id() != id)
                    .map(|successor| Box::new(session_info(state, graph, own, successor)));
                Some(InView::Session {
                    info: Box::new(session_info(state, graph, own, session)),
                    successor,
                })
            }
            Detail::Agent(id) => {
                let detail = view::agent_detail(state, &id, events, Some(own))?;
                let now = jiff::Timestamp::from_millisecond(i64::try_from(now_ms).ok()?).ok()?;
                Some(InView::Agent {
                    text: render::agent_detail_for(
                        &detail,
                        Some(usize::from(width).min(100)),
                        Format::Styled(WideTables::Unwrapped),
                        now,
                    ),
                    id,
                })
            }
            Detail::Diff(id) => {
                let TaskEntry::Live(item) = state.task(id)? else {
                    return None;
                };
                let comments = events
                    .iter()
                    .filter_map(|event| {
                        let EventBody::Commented(comment) = &event.content.body else {
                            return None;
                        };
                        let lines = comment.lines.clone().filter(|_| comment.item == id)?;
                        let resolved = item
                            .item()
                            .comments()
                            .get(&CommentId::from(event.id()))
                            .is_some_and(|folded| folded.resolved().is_some());
                        Some(PostedComment {
                            by: who(state, own, &event.content.actor),
                            comment: LineComment {
                                kind: comment.kind,
                                lines,
                                text: comment.text.clone(),
                            },
                            resolved,
                        })
                    })
                    .collect();
                Some(InView::Diff { id, comments })
            }
            Detail::WorkAt { item, comment } => {
                let TaskEntry::Live(live) = state.task(item)? else {
                    return None;
                };
                let by = who(state, own, &live.item().comments().get(&comment)?.by);
                let shown = match state.comment_snapshot(item, comment)? {
                    CommentSnapshot::Taken { .. } => "as it was then".to_owned(),
                    CommentSnapshot::Parked { blocker, .. } => {
                        format!("as its session parked on blocker {}", blocker.short())
                    }
                };
                Some(InView::WorkAt {
                    item,
                    comment,
                    title: format!("work at comment {} by {by}, {shown}", comment.short()),
                })
            }
            // Gone once fixed.
            Detail::Flag(flag) => flagged.contains(&flag).then(|| InView::Flag {
                text: render::flag_detail_for(&flag, Some(usize::from(width).min(100))).into(),
                flag,
            }),
        }
    }
}

/// The session of `item` that `enter` opens from it: the live one, else the latest.
fn task_session(state: &State, item: TaskId) -> Option<&Session> {
    state
        .sessions()
        .filter(|session| session.task() == item)
        .max_by_key(|session| (session.is_live(), session.started()))
}

/// The agents, each with its live sessions and the latest that ended.
fn agents(state: &State, graph: &DependencyGraph, own: DeviceKey) -> Vec<AgentInfo> {
    let hosted = state
        .devices()
        .find(|info| info.device == own)
        .and_then(|info| info.profile)
        .map(|profile| profile.agents.clone())
        .unwrap_or_default();
    state
        .agents()
        .map(|(id, definition)| {
            let mut sessions: Vec<&Session> = state
                .sessions()
                .filter(|session| session.agent() == id)
                .collect();
            sessions.sort_by_key(|session| (session.is_live(), session.started()));
            sessions.reverse();
            let live = sessions.iter().filter(|session| session.is_live()).count();
            AgentInfo {
                id: id.clone(),
                view: view::agent_view(state, id, definition),
                // A device runs the agents of its own principal only; another member's may have the
                // same name.
                capacity: (state.principal_of(&own) == Some(id.principal))
                    .then(|| hosted.get(&id.name).copied())
                    .flatten(),
                stats: state.agent_stats(id),
                sessions: sessions
                    .into_iter()
                    .take(live + ENDED_SESSIONS)
                    .map(|session| session_info(state, graph, own, session))
                    .collect(),
            }
        })
        .collect()
}

fn task_groups(sources: &Sources, listing: TaskListing) -> Vec<TaskGroup> {
    let Sources {
        state,
        graph,
        comment_texts,
        machine_faults,
        ..
    } = *sources;
    let found: Option<BTreeSet<TaskId>> = listing.search.map(|query| {
        search(state, &query, comment_texts, SearchScope::Live)
            .iter()
            .map(|hit| hit.item.id())
            .collect()
    });
    let summaries = sorted_views(state, crate::commands::Scope::Live, listing.order)
        .into_iter()
        .filter(|item| {
            found
                .as_ref()
                .is_none_or(|found| found.contains(&item.id()))
        })
        .map(|view| {
            let mut summary = view::summary(state, graph, view);
            summary.set_cannot_merge(machine_faults);
            summary
        })
        .collect();
    view::group_tasks(listing.grouping, summaries)
}

/// The bundles to list with `items`: the live ones, then the archived ones a listed task is in.
fn listed_bundles(state: &State, items: &[TaskGroup]) -> Vec<BundleSummary> {
    let held: HashSet<BundleId> = items
        .iter()
        .flat_map(|group| &group.tasks)
        .filter_map(|item| item.bundle.as_ref().map(|bundle| bundle.id))
        .collect();
    view::bundle_list(state, true)
        .into_iter()
        .filter(|bundle| !bundle.archived || held.contains(&bundle.id))
        .collect()
}

/// Work the daemon moved from `review` back to `open`, as when approved work conflicts with the
/// target: the principal did not make the move, and may miss it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MovedBack {
    pub item: TaskId,
    /// The first sentence of the comment the move names as its reason.
    pub reason: String,
}

/// The moves back among the `new` events: those the daemon made from `review` to `open` naming a
/// comment that says why. Each is read against the events of its item before it, which
/// `item_events` has in the order they were applied, the move among them.
pub fn moves_back<'a>(
    new: &[Event],
    item_events: &dyn Fn(ItemId) -> &'a [Event],
) -> Vec<MovedBack> {
    let mut moves = Vec::new();
    for event in new {
        let EventBody::TaskMoved(moved) = &event.content.body else {
            continue;
        };
        let (Actor::Daemon(_), TaskState::Open, Some(because)) =
            (&event.content.actor, moved.to, moved.because)
        else {
            continue;
        };
        let events = item_events(moved.task.into());
        let Some(index) = events.iter().position(|known| known.id() == event.id()) else {
            continue;
        };
        let before = &events[..index];
        let from = before.iter().rev().find_map(|earlier| {
            if let EventBody::TaskMoved(earlier) = &earlier.content.body
                && earlier.task == moved.task
            {
                Some(earlier.to)
            } else {
                None
            }
        });
        let reason = before.iter().rev().find_map(|earlier| {
            if let EventBody::Commented(comment) = &earlier.content.body
                && CommentId::from(earlier.id()) == because
            {
                Some(first_sentence(&comment.text))
            } else {
                None
            }
        });
        if from == Some(TaskState::Review)
            && let Some(reason) = reason
        {
            moves.push(MovedBack {
                item: moved.task,
                reason,
            });
        }
    }
    moves
}

/// The first sentence of `text`, without its full stop, to go after a colon: `Merging into main
/// conflicts in a.rs. The next session…` is `merging into main conflicts in a.rs`.
fn first_sentence(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let sentence = line.split_once(". ").map_or(line, |(first, _)| first);
    let sentence = sentence.trim().trim_end_matches('.');
    // A capital starts the sentence, unless the word is all capitals: `README`.
    let mut characters = sentence.chars();
    match (characters.next(), characters.next()) {
        (Some(first), Some(second)) if second.is_lowercase() => {
            format!("{}{}", first.to_lowercase(), &sentence[first.len_utf8()..])
        }
        _ => sentence.to_owned(),
    }
}

impl Detail {
    /// Where a detail starts: a transcript at its end, which is what happens now.
    pub(super) fn start(&self) -> Scroll {
        match self {
            Detail::Task(_)
            | Detail::Bundle(_)
            | Detail::Agent(_)
            | Detail::Flag(_)
            | Detail::Diff(_)
            | Detail::WorkAt { .. } => Scroll::At(0),
            Detail::Session(_) => Scroll::END,
        }
    }
}

impl InboxEntry {
    /// The blocker this is, if it is one: its item and its comment.
    pub fn blocker(&self) -> Option<(TaskId, CommentId)> {
        match self {
            InboxEntry::Blocker { item, comment, .. } => Some((item.id, *comment)),
            InboxEntry::Permission { .. }
            | InboxEntry::Review { .. }
            | InboxEntry::Draft { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::MachineFault { .. }
            | InboxEntry::LostPush { .. }
            | InboxEntry::UnrelatedTarget { .. }
            | InboxEntry::MissingTarget { .. }
            | InboxEntry::RewrittenOrigin { .. }
            | InboxEntry::AtOrigin { .. } => None,
        }
    }

    /// The review this is, if it is one: its item, and the commit that was submitted.
    pub fn review(&self) -> Option<(TaskId, Option<CommitId>)> {
        match self {
            InboxEntry::Review { item, commit, .. } => Some((item.id, *commit)),
            InboxEntry::Permission { .. }
            | InboxEntry::Blocker { .. }
            | InboxEntry::Draft { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::MachineFault { .. }
            | InboxEntry::LostPush { .. }
            | InboxEntry::UnrelatedTarget { .. }
            | InboxEntry::MissingTarget { .. }
            | InboxEntry::RewrittenOrigin { .. }
            | InboxEntry::AtOrigin { .. } => None,
        }
    }

    /// The draft of an agent this is, if it is one.
    pub fn draft(&self) -> Option<ItemId> {
        match self {
            InboxEntry::Draft { item, .. } => Some(item.id()),
            InboxEntry::Permission { .. }
            | InboxEntry::Blocker { .. }
            | InboxEntry::Review { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::MachineFault { .. }
            | InboxEntry::LostPush { .. }
            | InboxEntry::UnrelatedTarget { .. }
            | InboxEntry::MissingTarget { .. }
            | InboxEntry::RewrittenOrigin { .. }
            | InboxEntry::AtOrigin { .. } => None,
        }
    }

    /// The review of `item` this is, if it is one: the commit that was submitted.
    pub fn review_of(&self, item: TaskId) -> Option<Option<CommitId>> {
        self.review()
            .filter(|(reviewed, _)| *reviewed == item)
            .map(|(_, commit)| commit)
    }
}

impl InboxEntry {
    /// The permission request this is, if it is one.
    pub fn request(&self) -> Option<Request> {
        match self {
            InboxEntry::Permission {
                session, since_ms, ..
            } => Some(Request {
                session: *session,
                since_ms: *since_ms,
            }),
            InboxEntry::Blocker { .. }
            | InboxEntry::Review { .. }
            | InboxEntry::Draft { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::MachineFault { .. }
            | InboxEntry::LostPush { .. }
            | InboxEntry::UnrelatedTarget { .. }
            | InboxEntry::MissingTarget { .. }
            | InboxEntry::RewrittenOrigin { .. }
            | InboxEntry::AtOrigin { .. } => None,
        }
    }
}
