//! Bundles: in lists with their progress, and in detail with their tasks.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::Serialize;
use wf_core::event::Event;
use wf_core::graph::DependencyGraph;
use wf_core::id::{BundleId, HashId};
use wf_core::identity::DeviceKey;
use wf_core::item::{Bundle, BundleState, Priority, TaskEntry};
use wf_core::policy::BranchName;
use wf_core::shown::ShownState;
use wf_core::state::State;
use wf_daemon::MachineFaults;

use super::detail::{
    ActivityView, BacklinkView, BodyPartView, activity_views, backlink_views, body_parts,
};
use super::item::{ItemSummary, StepsView, steps_view, summary};
use super::{ActorView, actor_view, timestamp};

/// The bundle a task is in, as lists name it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BundleRefView {
    pub id: BundleId,
    pub title: String,
    pub state: BundleState,
    pub priority: Option<Priority>,
}

pub fn bundle_ref_view(bundle: &Bundle) -> BundleRefView {
    BundleRefView {
        id: bundle.id(),
        title: bundle.title().to_string(),
        state: bundle.state(),
        priority: bundle.priority(),
    }
}

/// `#k3f7a2 "Several principals" (open)`, as `wf task list --group-by bundle` heads its groups.
pub fn bundle_label(bundle: &BundleRefView) -> String {
    format!(
        "#{} \"{}\" ({})",
        bundle.id.short(),
        bundle.title,
        bundle.state
    )
}

/// How far the tasks of a bundle got: computed, never stored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProgressView {
    /// How many of its tasks, archived ones too, are in each state; states without any are left
    /// out.
    pub tasks: BTreeMap<ShownState, usize>,
    /// How many steps of its live tasks are checked off; `None` without steps.
    pub steps: Option<StepsView>,
}

impl ProgressView {
    pub fn total(&self) -> usize {
        self.tasks.values().sum()
    }

    /// The tasks that are done or cancelled.
    pub fn finished(&self) -> usize {
        self.tasks
            .iter()
            .filter(|(state, _)| state.is_terminal())
            .map(|(_, count)| count)
            .sum()
    }
}

fn progress(state: &State, bundle: BundleId) -> ProgressView {
    let mut tasks = BTreeMap::new();
    let (mut done, mut total) = (0, 0);
    for member in state.bundle_members(bundle) {
        if let Some(shown) = state.shown_state(member.id()) {
            *tasks.entry(shown).or_default() += 1;
        }
        if member.item().archived_at().is_none()
            && let Some(steps) = steps_view(member)
        {
            done += steps.done;
            total += steps.total;
        }
    }
    ProgressView {
        tasks,
        steps: (total > 0).then_some(StepsView { done, total }),
    }
}

/// One line of `wf bundle list`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BundleSummary {
    pub id: BundleId,
    pub title: String,
    pub state: BundleState,
    pub priority: Option<Priority>,
    /// The target of its tasks that name none of their own; `None` where that is the policy's.
    pub target: Option<BranchName>,
    pub progress: ProgressView,
    pub archived: bool,
}

pub fn bundle_summary(state: &State, bundle: &Bundle) -> BundleSummary {
    BundleSummary {
        id: bundle.id(),
        title: bundle.title().to_string(),
        state: bundle.state(),
        priority: bundle.priority(),
        target: bundle
            .target()
            .and_then(|target| super::not_the_policys(state, target)),
        progress: progress(state, bundle.id()),
        archived: bundle.item().archived_at().is_some(),
    }
}

/// The bundles, the live ones by priority and the archived ones after them when `archived`.
pub fn bundle_list(state: &State, archived: bool) -> Vec<BundleSummary> {
    let mut bundles: Vec<&Bundle> = state
        .bundles()
        .filter(|bundle| archived || bundle.item().archived_at().is_none())
        .collect();
    bundles.sort_by(|first, second| {
        let archived = |bundle: &Bundle| bundle.item().archived_at();
        (archived(first).is_some(), archived(first))
            .cmp(&(archived(second).is_some(), archived(second)))
            .then_with(|| first.cmp_by_priority(second))
    });
    bundles
        .into_iter()
        .map(|bundle| bundle_summary(state, bundle))
        .collect()
}

/// What `wf bundle show` prints.
#[derive(Serialize)]
pub struct BundleDetail {
    #[serde(flatten)]
    pub summary: BundleSummary,
    pub body: Vec<BodyPartView>,
    pub author: ActorView,
    pub created: Timestamp,
    pub updated: Timestamp,
    /// Its tasks, archived ones too, most urgent first.
    pub tasks: Vec<ItemSummary>,
    pub referenced_by: Vec<BacklinkView>,
    /// Everything that happened to the bundle, oldest first.
    pub activity: Vec<ActivityView>,
    pub flags: Vec<String>,
}

impl BundleDetail {
    /// Marks the tasks whose approved work this device could not merge, from what the daemon says
    /// is wrong with the machine.
    pub fn set_cannot_merge(&mut self, faults: &MachineFaults) {
        for task in &mut self.tasks {
            task.set_cannot_merge(faults);
        }
    }
}

pub fn bundle_detail(
    state: &State,
    own: DeviceKey,
    graph: &DependencyGraph,
    bundle: &Bundle,
    events: &[Event],
) -> BundleDetail {
    let mut members: Vec<TaskEntry<'_>> = state
        .bundle_members(bundle.id())
        .filter_map(|member| state.task(member.id()))
        .collect();
    members.sort_by(|first, second| match (first, second) {
        (TaskEntry::Live(first), TaskEntry::Live(second)) => first.cmp_by_priority(second),
        (TaskEntry::Live(_), TaskEntry::Archived(_)) => std::cmp::Ordering::Less,
        (TaskEntry::Archived(_), TaskEntry::Live(_)) => std::cmp::Ordering::Greater,
        (TaskEntry::Archived(first), TaskEntry::Archived(second)) => {
            (first.archived_at(), first.id()).cmp(&(second.archived_at(), second.id()))
        }
    });
    let tasks: Vec<ItemSummary> = members
        .into_iter()
        .map(|member| summary(state, graph, member))
        .collect();
    let unfinished = tasks
        .iter()
        .filter(|task| !task.archived && !task.state.is_terminal())
        .count();
    let mut flags = Vec::new();
    match bundle.state() {
        BundleState::Draft => flags.push(
            "draft: nothing starts its tasks until `wf bundle open`".to_string(),
        ),
        BundleState::Open => {}
        finished @ (BundleState::Done | BundleState::Cancelled) if unfinished > 0 => {
            flags.push(format!(
                "{finished}, but {unfinished} of its tasks are not: nothing starts them; finish, cancel or move them out with `wf task edit --no-bundle`"
            ))
        }
        BundleState::Done | BundleState::Cancelled => {}
    }
    let entries = state.activity(bundle.id().into(), events);
    let body = bundle.item().written_body();
    BundleDetail {
        summary: bundle_summary(state, bundle),
        body: body_parts(body),
        author: actor_view(state, bundle.item().author()),
        created: timestamp(bundle.created()),
        updated: timestamp(bundle.item().updated()),
        tasks,
        referenced_by: backlink_views(state, bundle.id().into()),
        activity: activity_views(state, own, bundle.item(), body, &entries),
        flags,
    }
}
