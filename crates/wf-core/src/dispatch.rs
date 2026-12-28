//! Which agent takes which item: the selection the dispatcher makes, and `wf task list --ready
//! --for` shows. Pure functions of the state and the device the agent runs on.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::fmt;

use crate::autonomy::StartMode;
use crate::crdt::Lww;
use crate::event::DeviceProfile;
use crate::graph::{DependencyGraph, Readiness};
use crate::id::SessionId;
use crate::identity::{AgentId, DeviceKey};
use crate::item::{Task, TaskState};
use crate::name::Requirement;
use crate::review::ReviewStatus;
use crate::session::{AgentRole, SessionRole};
use crate::state::{AgentDefinition, State};

/// How far the work on an item got, in the order the dispatcher takes items of one priority:
/// started work is finished before new work starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Progress {
    /// The latest review requested changes and change requests are still open.
    SentBack,
    /// Work sessions ran on it, and no review sent it back: released, or moved back to open
    /// after a merge conflict.
    Started,
    NeverStarted,
}

/// Why no agent can take a task: what it requires that no agent with the `work` role offers on a
/// device that hosts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnmetRequirements {
    /// Those no agent offers; at least one.
    Missing(BTreeSet<Requirement>),
    /// Everything the task requires: some agent offers each, and none offers all.
    NeverTogether(BTreeSet<Requirement>),
}

/// `no agent offers gpu or rust`, `no agent offers gpu and rust together`.
impl fmt::Display for UnmetRequirements {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Missing(requirements) => {
                write!(formatter, "no agent offers {}", list(requirements, "or"))
            }
            Self::NeverTogether(requirements) => write!(
                formatter,
                "no agent offers {} together",
                list(requirements, "and")
            ),
        }
    }
}

/// `gpu, os:linux and rust`, with `conjunction` before the last.
fn list(requirements: &BTreeSet<Requirement>, conjunction: &str) -> String {
    let mut names: Vec<String> = requirements.iter().map(ToString::to_string).collect();
    match names.pop() {
        Some(last) if !names.is_empty() => format!("{} {conjunction} {last}", names.join(", ")),
        Some(only) => only,
        None => String::new(),
    }
}

impl State {
    /// What the device says about itself, if it has said anything.
    pub fn device_profile(&self, device: DeviceKey) -> Option<&DeviceProfile> {
        let workforce = self.workforce.as_ref()?;
        if !workforce.devices.contains_key(&device) {
            return None;
        }
        workforce.profiles.get(&device).map(Lww::value)
    }

    /// The agents of the principal of `device` that the device hosts and that the dispatcher
    /// starts by itself: none on a removed one.
    pub fn auto_agents(&self, device: DeviceKey) -> Vec<(AgentId, &AgentDefinition)> {
        if self.is_removed(device) {
            return Vec::new();
        }
        let (Some(principal), Some(profile)) =
            (self.principal_of(&device), self.device_profile(device))
        else {
            return Vec::new();
        };
        profile
            .agents
            .keys()
            .filter_map(|name| {
                let definition = self.agent(name, principal)?;
                (definition.autonomy.start == StartMode::Auto).then(|| {
                    (
                        AgentId {
                            principal,
                            name: name.clone(),
                        },
                        definition,
                    )
                })
            })
            .collect()
    }

    /// Whether the device and the agent can take another session. Parked sessions count. A removed
    /// device takes none.
    pub fn has_free_slot(&self, device: DeviceKey, agent: &AgentId) -> bool {
        if self.is_removed(device) {
            return false;
        }
        let Some(profile) = self.device_profile(device) else {
            return false;
        };
        let Some(agent_limit) = profile.agents.get(&agent.name) else {
            return false;
        };
        let live =
            |session: &&crate::session::Session| session.is_live() && session.device() == device;
        let on_device = self.sessions().filter(live).count();
        let of_agent = self
            .sessions()
            .filter(live)
            .filter(|session| session.agent() == agent)
            .count();
        on_device < profile.max_sessions as usize && of_agent < *agent_limit as usize
    }

    /// What `agent` brings to an item on `device`: its capabilities and the hardware of the device.
    pub fn offered(&self, device: DeviceKey, agent: &AgentDefinition) -> BTreeSet<Requirement> {
        let mut offered: BTreeSet<Requirement> = agent.capabilities.iter().cloned().collect();
        if let Some(profile) = self.device_profile(device) {
            offered.extend(profile.hardware_requirements());
        }
        offered
    }

    /// What each agent `counts` accepts offers on each device that hosts it and was not removed.
    pub(crate) fn offers(
        &self,
        counts: impl Fn(&AgentDefinition) -> bool,
    ) -> Vec<BTreeSet<Requirement>> {
        self.agents()
            .filter(|(_, definition)| counts(definition))
            .flat_map(|(id, definition)| {
                self.devices()
                    .filter(move |device| {
                        device.principal == id.principal
                            && device.removed.is_none()
                            && device
                                .profile
                                .is_some_and(|profile| profile.agents.contains_key(&id.name))
                    })
                    .map(move |device| self.offered(device.device, definition))
            })
            .collect()
    }

    /// What keeps every agent from taking `item`: `None` when one with the `work` role meets all
    /// its requirements on a device that hosts it, or it has none. Agents the principal starts by
    /// hand count, and so do busy and offline devices, for those only take waiting.
    pub fn unmet_requirements(&self, item: &Task) -> Option<UnmetRequirements> {
        let required: BTreeSet<Requirement> = item.requires().values().cloned().collect();
        if required.is_empty() {
            return None;
        }
        let offers = self.offers(|definition| definition.roles.contains(AgentRole::Work));
        if offers.iter().any(|offered| required.is_subset(offered)) {
            return None;
        }
        let missing: BTreeSet<Requirement> = required
            .iter()
            .filter(|need| !offers.iter().any(|offered| offered.contains(*need)))
            .cloned()
            .collect();
        Some(if missing.is_empty() {
            UnmetRequirements::NeverTogether(required)
        } else {
            UnmetRequirements::Missing(missing)
        })
    }

    /// How far the work on `item` got.
    pub fn progress(&self, item: &Task) -> Progress {
        let changes_open = item
            .item()
            .comments()
            .values()
            .any(|comment| comment.kind.is_change_request() && comment.is_open());
        if changes_open && self.review_status(item.id()) == Some(ReviewStatus::ChangesRequested) {
            return Progress::SentBack;
        }
        let worked_on = self
            .sessions_of(item.id())
            .any(|session| session.role() == SessionRole::Work);
        if worked_on {
            Progress::Started
        } else {
            Progress::NeverStarted
        }
    }

    /// The order the dispatcher takes ready items in: priority (`P0` first, none last), that of
    /// the task's bundle first and then the task's own, a task without a bundle counting its own
    /// for both; then [`Progress`], then fewer unchecked steps, then, for started work, more
    /// checked steps, so what finishes soonest goes first; then creation time and id.
    pub fn dispatch_order(&self, item: &Task) -> impl Ord + use<> {
        let progress = self.progress(item);
        let checked = item.steps().filter(|step| step.done).count();
        let unchecked = item.steps().count() - checked;
        let more_checked = match progress {
            Progress::Started => checked,
            Progress::SentBack | Progress::NeverStarted => 0,
        };
        let bundle_priority = match self.bundle_of(item) {
            Some(bundle) => bundle.priority(),
            None => item.priority(),
        };
        (
            bundle_priority.is_none(),
            bundle_priority,
            item.priority().is_none(),
            item.priority(),
            progress,
            unchecked,
            Reverse(more_checked),
            item.created(),
            item.id(),
        )
    }

    /// The ready items `agent` may take on `device`: none without the `work`
    /// role, and with it those with every requirement met by its capabilities or the hardware of the device, and not waiting for the
    /// principal after sessions that did not finish. They come in [`State::dispatch_order`]: most
    /// urgent first, and within a priority work sent back by review, then other started work,
    /// then new work, each with the fewest unchecked steps first. An active item whose work only
    /// `expired` sessions ([`State::expired`]) hold counts as ready, to take over.
    pub fn dispatchable(
        &self,
        device: DeviceKey,
        agent: &AgentId,
        expired: &BTreeSet<SessionId>,
    ) -> Vec<&Task> {
        let Some(definition) = self.agent(&agent.name, agent.principal) else {
            return Vec::new();
        };
        if !definition.roles.contains(AgentRole::Work) {
            return Vec::new();
        }
        let offered = self.offered(device, definition);

        let graph = self.dependency_graph();
        let mut dispatchable: Vec<&Task> = self
            .live_tasks()
            .filter(|item| {
                // An unstaffed task too: `device` may not host `agent` yet, and could if it did.
                matches!(
                    self.readiness(&graph, item),
                    Some(Readiness::Ready | Readiness::Unstaffed)
                ) || self.ready_to_take_over(&graph, item, expired)
            })
            .filter(|item| item.requires().values().all(|need| offered.contains(need)))
            .filter(|item| {
                self.recovery(item.id(), &SessionRole::Work)
                    .allows_attempt()
            })
            .collect();
        dispatchable.sort_by_cached_key(|item| self.dispatch_order(item));
        dispatchable
    }

    /// Whether `item` is active, only `expired` sessions hold its work, and it would be ready
    /// without them: no open blocker and every dependency done.
    fn ready_to_take_over(
        &self,
        graph: &DependencyGraph,
        item: &Task,
        expired: &BTreeSet<SessionId>,
    ) -> bool {
        let mut claimants = self
            .sessions_of(item.id())
            .filter(|session| session.is_live() && session.role() == SessionRole::Work);
        let held_only_by_expired = claimants
            .next()
            .is_some_and(|first| expired.contains(&first.id()))
            && claimants.all(|claimant| expired.contains(&claimant.id()));
        item.state() == TaskState::Active
            && held_only_by_expired
            && !item.is_held_up()
            && self.unfinished_dependencies(graph, item.id()).is_empty()
    }
}
