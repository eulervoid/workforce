//! Items in lists: one summary per item, grouped as `wf task list` shows them.

use std::collections::BTreeMap;

use serde::Serialize;
use wf_core::graph::{DependencyGraph, Readiness};
use wf_core::id::{BundleId, TaskId};
use wf_core::identity::AgentId;
use wf_core::item::{Priority, Task, TaskEntry};
use wf_core::resolve::MentionTarget;
use wf_core::shown::ShownState;
use wf_core::state::State;
use wf_core::stats::{AgentStats, ItemStats, ProjectStats};
use wf_daemon::MachineFaults;

use super::bundle::{BundleRefView, bundle_label, bundle_ref_view};
use crate::cli::TaskGrouping;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemRefView {
    pub id: TaskId,
    pub title: String,
    pub state: ShownState,
    pub priority: Option<Priority>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemSummary {
    pub id: TaskId,
    pub title: String,
    pub state: ShownState,
    pub priority: Option<Priority>,
    /// `None` unless the item is open.
    pub readiness: Option<Readiness>,
    /// What holds the item up; `None` when nothing does.
    pub waiting: Option<Waiting>,
    pub blocked_by: Vec<ItemRefView>,
    /// Live items waiting on this one, highest priority first.
    pub blocking: Vec<ItemRefView>,
    pub labels: Vec<String>,
    /// The item's lane, or the policy's for tasks; none for an archived item in a list.
    pub lane: Option<String>,
    /// How many steps of the body are checked off; `None` without steps.
    pub steps: Option<StepsView>,
    /// The bundle it is in; none for an archived item in a list.
    pub bundle: Option<BundleRefView>,
    pub archived: bool,
}

/// What holds an item up. Not [`Readiness::Blocked`], which waits on dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Waiting {
    /// An open blocker waits for an answer.
    Blocker,
    /// The item is in review and changes were requested that nothing resolved yet.
    ChangeRequests,
    /// The work is approved, and this device could not merge it; it is tried again. Only the daemon
    /// knows, so [`ItemSummary::set_cannot_merge`] sets it.
    CannotMerge,
}

impl ItemSummary {
    /// Marks approved work that this device could not merge, from what the daemon says is wrong
    /// with the machine.
    pub fn set_cannot_merge(&mut self, faults: &MachineFaults) {
        let failed = || {
            faults
                .cannot_merge
                .iter()
                .any(|failed| failed.item == self.id)
        };
        // The log may have moved on since the daemon was asked, and an open blocker comes first.
        if self.state == ShownState::Merging && self.waiting.is_none() && failed() {
            self.waiting = Some(Waiting::CannotMerge);
        }
    }
}

/// An open blocker comes first: it waits for an answer before anything else goes on.
fn waiting(item: &Task, shown: ShownState) -> Option<Waiting> {
    if item.item().has_open_blocker() {
        return Some(Waiting::Blocker);
    }
    let changes_open = item
        .item()
        .comments()
        .values()
        .any(|comment| comment.kind.is_change_request() && comment.is_open());
    // Once the work is approved, change requests hold it up no more.
    (shown == ShownState::Review && changes_open).then_some(Waiting::ChangeRequests)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct StepsView {
    pub done: usize,
    pub total: usize,
}

pub(super) fn steps_view(item: &Task) -> Option<StepsView> {
    let (done, total) = item.steps().fold((0, 0), |(done, total), step| {
        (done + usize::from(step.done), total + 1)
    });
    (total > 0).then_some(StepsView { done, total })
}

/// The shown state of a task taken from `state`.
fn shown_state(state: &State, view: TaskEntry<'_>) -> ShownState {
    state
        .shown_state(view.id())
        .expect("the task is one of the state")
}

pub fn item_ref_view(state: &State, view: TaskEntry<'_>) -> ItemRefView {
    let priority = match view {
        TaskEntry::Live(item) => item.priority(),
        TaskEntry::Archived(_) => None,
    };
    ItemRefView {
        id: view.id(),
        title: view.title().to_string(),
        state: shown_state(state, view),
        priority,
    }
}

/// What `wf stats` shows: the workforce as a whole, each agent that had sessions, and each item
/// that was worked on.
#[derive(Serialize)]
pub struct StatsView {
    pub workforce: ProjectStats,
    pub agents: Vec<AgentStatsView>,
    pub items: Vec<ItemStatsView>,
}

/// One line of `wf stats` for an agent that had sessions, removed ones included.
#[derive(Serialize)]
pub struct AgentStatsView {
    pub agent: String,
    #[serde(flatten)]
    pub stats: AgentStats,
}

/// The stats at `now_ms`: agents by their label.
pub fn stats_view(state: &State, now_ms: u64) -> StatsView {
    let agents: std::collections::BTreeSet<&AgentId> =
        state.sessions().map(|session| session.agent()).collect();
    let mut agents: Vec<AgentStatsView> = agents
        .into_iter()
        .map(|agent| AgentStatsView {
            agent: super::mention_label(state, &MentionTarget::Agent(agent.clone())),
            stats: state.agent_stats(agent),
        })
        .collect();
    agents.sort_by(|left, right| left.agent.cmp(&right.agent));
    StatsView {
        workforce: state.project_stats(now_ms),
        agents,
        items: item_stats_views(state, now_ms),
    }
}

/// One line of `wf stats`: an item that was worked on, and how that went.
#[derive(Serialize)]
pub struct ItemStatsView {
    #[serde(flatten)]
    pub item: ItemRefView,
    pub archived: bool,
    #[serde(flatten)]
    pub stats: ItemStats,
}

/// The items that had sessions, archived ones included, at `now_ms`: the most submissions first,
/// then the most change requests.
pub fn item_stats_views(state: &State, now_ms: u64) -> Vec<ItemStatsView> {
    let mut views: Vec<ItemStatsView> = state
        .tasks()
        .filter_map(|view| {
            let stats = state.item_stats(view.id(), now_ms)?;
            (stats.sessions > 0).then(|| ItemStatsView {
                item: item_ref_view(state, view),
                archived: matches!(view, TaskEntry::Archived(_)),
                stats,
            })
        })
        .collect();
    views.sort_by(|left, right| {
        (right.stats.submissions, right.stats.change_requests)
            .cmp(&(left.stats.submissions, left.stats.change_requests))
            .then_with(|| left.item.id.cmp(&right.item.id))
    });
    views
}

fn blocking_views(state: &State, graph: &DependencyGraph, item: &Task) -> Vec<ItemRefView> {
    let mut waiting: Vec<&Task> = graph
        .dependents(item.id())
        .filter_map(|id| match state.task(id) {
            Some(TaskEntry::Live(waiting)) => Some(waiting),
            Some(TaskEntry::Archived(_)) | None => None,
        })
        .collect();
    waiting.sort_by_key(|waiting| {
        (
            waiting.priority().is_none(),
            waiting.priority(),
            waiting.created(),
            waiting.id(),
        )
    });
    waiting
        .into_iter()
        .map(|waiting| item_ref_view(state, TaskEntry::Live(waiting)))
        .collect()
}

/// A task in a list: an archived one with little more than its title and state.
pub fn summary(state: &State, graph: &DependencyGraph, view: TaskEntry<'_>) -> ItemSummary {
    match view {
        TaskEntry::Live(item) => full_summary(state, graph, item),
        TaskEntry::Archived(_) => ItemSummary {
            id: view.id(),
            title: view.title().to_string(),
            state: shown_state(state, view),
            priority: None,
            readiness: None,
            waiting: None,
            blocked_by: Vec::new(),
            blocking: Vec::new(),
            labels: Vec::new(),
            lane: None,
            steps: None,
            bundle: None,
            archived: true,
        },
    }
}

/// Everything a summary says about `item`, archived or not.
pub(super) fn full_summary(state: &State, graph: &DependencyGraph, item: &Task) -> ItemSummary {
    let policy = &state.policy().expect("a workforce has a policy").policy;
    let shown = shown_state(state, TaskEntry::of(item));
    ItemSummary {
        id: item.id(),
        title: item.title().to_string(),
        state: shown,
        priority: item.priority(),
        readiness: state.readiness(graph, item),
        waiting: waiting(item, shown),
        blocked_by: state
            .unfinished_dependencies(graph, item.id())
            .iter()
            .map(|dependency| {
                item_ref_view(
                    state,
                    state.task(dependency.item).expect("dependencies exist"),
                )
            })
            .collect(),
        blocking: blocking_views(state, graph, item),
        labels: item.labels().values().map(ToString::to_string).collect(),
        lane: Some(item.effective_lane(policy).to_string()),
        steps: steps_view(item),
        bundle: state.bundle_of(item).map(bundle_ref_view),
        archived: item.item().archived_at().is_some(),
    }
}

/// One group of `wf task list --group-by`; `group` names the state, readiness or label the items share.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ItemGroup {
    pub group: String,
    pub items: Vec<ItemSummary>,
}

/// Open items by readiness; everything else together.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ReadinessGroup {
    Open(Readiness),
    NotOpen,
}

fn collect_groups<Key: Ord>(
    entries: Vec<ItemSummary>,
    key: impl Fn(&ItemSummary) -> Key,
    label: impl Fn(&Key) -> String,
) -> Vec<ItemGroup> {
    let mut groups: BTreeMap<Key, Vec<ItemSummary>> = BTreeMap::new();
    for summary in entries {
        groups.entry(key(&summary)).or_default().push(summary);
    }
    groups
        .into_iter()
        .map(|(key, items)| ItemGroup {
            group: label(&key),
            items,
        })
        .collect()
}

/// A group keyed by an optional value. Values sort by their own order; items without a value
/// come last.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Assigned<T> {
    Value(T),
    Unassigned,
}

impl<T> From<Option<T>> for Assigned<T> {
    fn from(value: Option<T>) -> Self {
        value.map_or(Assigned::Unassigned, Assigned::Value)
    }
}

fn assigned_name(key: &Assigned<String>, unassigned: &str) -> String {
    match key {
        Assigned::Value(name) => name.clone(),
        Assigned::Unassigned => unassigned.to_string(),
    }
}

/// An item with several labels is listed under each of them.
fn group_by_label(entries: Vec<ItemSummary>) -> Vec<ItemGroup> {
    let mut groups: BTreeMap<Assigned<String>, Vec<ItemSummary>> = BTreeMap::new();
    for summary in entries {
        if summary.labels.is_empty() {
            groups
                .entry(Assigned::Unassigned)
                .or_default()
                .push(summary);
            continue;
        }
        for label in &summary.labels {
            groups
                .entry(Assigned::Value(label.clone()))
                .or_default()
                .push(summary.clone());
        }
    }
    groups
        .into_iter()
        .map(|(key, items)| ItemGroup {
            group: assigned_name(&key, "unlabeled"),
            items,
        })
        .collect()
}

/// By bundle, the most urgent first as the dispatcher takes them, then by creation; items without
/// one last.
fn group_by_bundle(entries: Vec<ItemSummary>) -> Vec<ItemGroup> {
    let mut groups: BTreeMap<Assigned<BundleKey>, Vec<ItemSummary>> = BTreeMap::new();
    for summary in entries {
        let key = Assigned::from(summary.bundle.clone().map(BundleKey));
        groups.entry(key).or_default().push(summary);
    }
    groups
        .into_iter()
        .map(|(key, items)| ItemGroup {
            group: match key {
                Assigned::Value(BundleKey(bundle)) => bundle_label(&bundle),
                Assigned::Unassigned => "no_bundle".to_string(),
            },
            items,
        })
        .collect()
}

/// A bundle as `wf task list --group-by bundle` orders them: by priority, none last, then by id.
#[derive(PartialEq, Eq)]
struct BundleKey(BundleRefView);

impl BundleKey {
    fn order(&self) -> (bool, Option<Priority>, BundleId) {
        (self.0.priority.is_none(), self.0.priority, self.0.id)
    }
}

impl PartialOrd for BundleKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for BundleKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.order().cmp(&other.order())
    }
}

/// Groups `entries`, keeping their order inside each group.
pub fn group_items(grouping: TaskGrouping, entries: Vec<ItemSummary>) -> Vec<ItemGroup> {
    match grouping {
        TaskGrouping::Bundle => group_by_bundle(entries),
        TaskGrouping::Label => group_by_label(entries),
        TaskGrouping::Lane => collect_groups(
            entries,
            |summary| Assigned::from(summary.lane.clone()),
            |lane| assigned_name(lane, "no_lane"),
        ),
        TaskGrouping::Priority => collect_groups(
            entries,
            |summary| Assigned::from(summary.priority.map(|priority| priority.to_string())),
            |priority| assigned_name(priority, "no_priority"),
        ),
        TaskGrouping::State => {
            collect_groups(entries, |summary| summary.state, |state| state.to_string())
        }
        TaskGrouping::Readiness => collect_groups(
            entries,
            |summary| match summary.readiness {
                Some(readiness) => ReadinessGroup::Open(readiness),
                None => ReadinessGroup::NotOpen,
            },
            |group| {
                match group {
                    ReadinessGroup::Open(readiness) => readiness.name(),
                    ReadinessGroup::NotOpen => "not_open",
                }
                .to_string()
            },
        ),
    }
}
