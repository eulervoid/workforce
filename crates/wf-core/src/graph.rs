//! The dependency graph, resolved at query time.
//!
//! `depends_on` must be acyclic, but concurrent links can form a cycle. Rejecting one would depend
//! on arrival order, so every edge is kept and the cycle is broken here, deterministically: edges
//! are taken in `(hlc, event id)` order and an edge that would close a cycle is ignored and flagged.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::crdt::Stamp;
use crate::id::{BundleId, CommentId, HashId, TaskId};
use crate::item::{Task, TaskEntry, TaskState};
use crate::remedy::Remedy;
use crate::session::SessionRole;
use crate::shown::ShownState;
use crate::state::State;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub from: TaskId,
    pub to: TaskId,
}

#[derive(Clone, Debug, Default)]
pub struct DependencyGraph {
    accepted: BTreeMap<TaskId, BTreeSet<TaskId>>,
    dependents: BTreeMap<TaskId, BTreeSet<TaskId>>,
    ignored: Vec<Edge>,
}

/// Why a dependency is not satisfied yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnfinishedDependency {
    pub item: TaskId,
    /// `None` when the dependency has not arrived yet.
    pub state: Option<ShownState>,
}

/// Why no session starts on a task, not even by hand: work would only wait for what others have to
/// do first, and what the principal stopped waits for them.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Blocked {
    #[error(
        "#{} is blocked: it depends on {}, which {} not done",
        .task.short(),
        dependency_list(.unfinished),
        if .unfinished.len() == 1 { "is" } else { "are" }
    )]
    Dependencies {
        task: TaskId,
        unfinished: Vec<UnfinishedDependency>,
    },
    #[error("#{} is blocked: a blocker on it is open", .task.short())]
    OpenBlocker { task: TaskId },
    /// A session does not take up a finished or cancelled task: it is opened again first.
    #[error("#{} is {state}", .task.short())]
    Finished { task: TaskId, state: TaskState },
    #[error("the {} of #{} was stopped", .role.name(), .task.short())]
    Stopped {
        task: TaskId,
        role: SessionRole,
        blocker: CommentId,
    },
}

impl Blocked {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::Dependencies { .. } => None,
            Self::OpenBlocker { task } => Some(Remedy::run(
                "answer it",
                format!("wf comment {} --resolve-blockers", task.short()),
            )),
            Self::Finished { task, .. } => Some(Remedy::run(
                "open it again first",
                format!("wf task open {}", task.short()),
            )),
            Self::Stopped { task, blocker, .. } => Some(Remedy::run(
                "let it start again",
                format!(
                    "wf comment {} \"...\" --resolve {}",
                    task.short(),
                    blocker.short()
                ),
            )),
        }
    }
}

/// `#a (draft), #b (cancelled)`.
fn dependency_list(unfinished: &[UnfinishedDependency]) -> String {
    unfinished
        .iter()
        .map(|dependency| {
            let state = dependency.state.map_or("not here yet", ShownState::name);
            format!("#{} ({state})", dependency.item.short())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// What an open item is waiting for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Readiness {
    /// Every dependency is done, no session works on the item, and some agent meets its
    /// requirements.
    Ready,
    /// Every dependency is done, and a live session holds the item.
    Claimed,
    /// Some dependency is not done yet, or a blocker on the item is open; no dependency was
    /// cancelled.
    Blocked,
    /// Nothing starts a session on the item until what holds it changes; no dependency was
    /// cancelled.
    Held(HeldBy),
    /// It would be ready, but no agent meets its requirements ([`State::unmet_requirements`]).
    Unstaffed,
    /// Some dependency was cancelled, so waiting will not free the item; someone has to act.
    Stranded,
}

/// What holds an open item, so that no session starts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeldBy {
    /// Its bundle is not `open` (SPEC §8, Bundles).
    Bundle(BundleId),
    /// A hold on the workforce stands (SPEC §9, Holds).
    Workforce,
}

impl Readiness {
    /// The name in `wf task list --group-by readiness` and in JSON.
    pub fn name(self) -> &'static str {
        match self {
            Readiness::Ready => "ready",
            Readiness::Claimed => "claimed",
            Readiness::Blocked => "blocked",
            Readiness::Held(_) => "held",
            Readiness::Unstaffed => "unstaffed",
            Readiness::Stranded => "stranded",
        }
    }
}

impl Serialize for Readiness {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.name())
    }
}

impl DependencyGraph {
    pub fn depends_on(&self, item: TaskId) -> impl Iterator<Item = TaskId> + '_ {
        self.accepted.get(&item).into_iter().flatten().copied()
    }

    /// Items that depend on `item` ("required by").
    pub fn dependents(&self, item: TaskId) -> impl Iterator<Item = TaskId> + '_ {
        self.dependents.get(&item).into_iter().flatten().copied()
    }

    /// Edges dropped because concurrent links formed a cycle.
    pub fn ignored(&self) -> &[Edge] {
        &self.ignored
    }

    pub fn is_ignored(&self, from: TaskId, to: TaskId) -> bool {
        self.ignored.contains(&Edge { from, to })
    }

    /// Whether `from` depends on `to`, directly or through other items.
    pub fn reaches(&self, from: TaskId, to: TaskId) -> bool {
        let mut stack = vec![from];
        let mut seen = BTreeSet::new();
        while let Some(current) = stack.pop() {
            if current == to {
                return true;
            }
            if seen.insert(current) {
                stack.extend(self.depends_on(current));
            }
        }
        false
    }
}

impl State {
    pub fn dependency_graph(&self) -> DependencyGraph {
        let mut edges: Vec<(Stamp, Edge)> = Vec::new();
        for item in self.tasks_including_archived() {
            for target in item.depends_on().values() {
                let stamp = item
                    .depends_on()
                    .newest_stamp(target)
                    .expect("a present element has an add");
                edges.push((
                    stamp,
                    Edge {
                        from: item.id(),
                        to: *target,
                    },
                ));
            }
        }
        edges.sort();

        let mut graph = DependencyGraph::default();
        for (_, edge) in edges {
            if graph.reaches(edge.to, edge.from) {
                graph.ignored.push(edge);
            } else {
                graph.accepted.entry(edge.from).or_default().insert(edge.to);
                graph
                    .dependents
                    .entry(edge.to)
                    .or_default()
                    .insert(edge.from);
            }
        }
        graph
    }

    /// Dependencies of `item` that are not done yet.
    pub fn unfinished_dependencies(
        &self,
        graph: &DependencyGraph,
        item: TaskId,
    ) -> Vec<UnfinishedDependency> {
        graph
            .depends_on(item)
            .filter_map(|dependency| {
                let state = self.shown_state(dependency);
                (state != Some(ShownState::Done)).then_some(UnfinishedDependency {
                    item: dependency,
                    state,
                })
            })
            .collect()
    }

    /// Refuses a work session on `task` once it is done or cancelled, which no session changes, and
    /// while a dependency is not done or a blocker on it is open,
    /// for a session there would only wait ([`State::session_waits`]). A hold does not refuse it:
    /// a start by hand goes on under a hold, as the principal decides.
    pub fn ensure_unblocked(&self, task: TaskId) -> Result<(), Blocked> {
        if let Some(state) = self.live_state(task).filter(|state| state.is_terminal()) {
            return Err(Blocked::Finished { task, state });
        }
        let unfinished = self.unfinished_dependencies(&self.dependency_graph(), task);
        if !unfinished.is_empty() {
            return Err(Blocked::Dependencies { task, unfinished });
        }
        let blocker_open = match self.task(task) {
            Some(TaskEntry::Live(live)) => live.is_held_up(),
            Some(TaskEntry::Archived(_)) | None => false,
        };
        if blocker_open {
            return Err(Blocked::OpenBlocker { task });
        }
        Ok(())
    }

    /// Where an open item stands with its dependencies; `None` for items that are not open.
    pub fn readiness(&self, graph: &DependencyGraph, item: &Task) -> Option<Readiness> {
        if item.item().archived_at().is_some() || item.state() != TaskState::Open {
            return None;
        }
        let unfinished = self.unfinished_dependencies(graph, item.id());
        Some(
            if unfinished
                .iter()
                .any(|dependency| dependency.state == Some(ShownState::Cancelled))
            {
                Readiness::Stranded
            } else if let Some(bundle) = self.held_by_bundle(item) {
                Readiness::Held(HeldBy::Bundle(bundle))
            } else if self.workforce_held() {
                Readiness::Held(HeldBy::Workforce)
            } else if !unfinished.is_empty() || item.is_held_up() {
                Readiness::Blocked
            } else if self.holder(item.id(), &SessionRole::Work).is_some() {
                Readiness::Claimed
            } else if self.unmet_requirements(item).is_some() {
                Readiness::Unstaffed
            } else {
                Readiness::Ready
            },
        )
    }

    /// `ready(i) ⇔ cat(i) = open ∧ every dependency is done ∧ no open blocker on i ∧ no live
    /// session holds i ∧ i's bundle, if any, is open ∧ no workforce hold stands ∧ some agent meets
    /// the requirements of i`.
    pub fn is_ready(&self, graph: &DependencyGraph, item: &Task) -> bool {
        self.readiness(graph, item) == Some(Readiness::Ready)
    }

    /// Ready items, most urgent first, oldest first within a priority. Items without a priority,
    /// because their type has none, come last.
    pub fn ready_tasks(&self) -> Vec<&Task> {
        let graph = self.dependency_graph();
        let mut ready: Vec<&Task> = self
            .live_tasks()
            .filter(|item| self.is_ready(&graph, item))
            .collect();
        ready.sort_by_key(|item| {
            (
                item.priority().is_none(),
                item.priority(),
                item.created(),
                item.id(),
            )
        });
        ready
    }
}
