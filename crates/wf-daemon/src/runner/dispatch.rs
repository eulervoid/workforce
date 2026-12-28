//! The dispatcher: queues what is ready to merge and starts agents on what they may take.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use wf_core::claims::Presence;
use wf_core::id::{HashId, TaskId, WorkforceId};
use wf_core::identity::AgentId;
use wf_core::identity::DeviceKey;
use wf_core::item::TaskState;
use wf_core::name::{AgentName, HarnessName};
use wf_core::placement::{Placement, Turn};
use wf_core::policy::AttributionConfig;
use wf_core::review::PendingMerge;
use wf_core::session::{AgentRole, SessionRole};
use wf_core::state::State;

use wf_vcs::{GitCli, VcsError};

use super::SessionError;
use super::merge::{Attempt, MergeRequest};
use super::offered::CheckedReviews;
use super::start::ensure_git_identity;
use crate::notify::Notifier;
use crate::sandbox::SandboxFault;
use crate::{Daemon, Loaded};

/// How often the dispatcher looks for work even when nothing changed.
const DISPATCH_TICK: Duration = Duration::from_secs(30);

/// How long an agent is not started again on an item it could not be started on. A cause such as
/// a full disk passes, so the item is tried again after it.
const RETRY_FAILED_START: Duration = Duration::from_secs(10 * 60);

/// When each agent last failed to start on an item.
type FailedStarts = std::collections::BTreeMap<(TaskId, AgentName), Instant>;

/// When this device first saw each claimable thing, an item in a role, with its turn come, so that
/// it waits as long as its rank asks ([`Placement::delay`]) from then on. A thing it no longer
/// sees, because a claim arrived or it cannot take it any more, is forgotten, and so is one it has
/// to hear from a device ranked ahead for, so its wait starts over once it is claimable again.
#[derive(Debug, Default)]
struct Waits {
    since: BTreeMap<(TaskId, SessionRole), Instant>,
    seen: BTreeSet<(TaskId, SessionRole)>,
}

impl Waits {
    /// Whether this device may start `item` in `role` at `now`, at `turn` for it, and otherwise
    /// when it may.
    fn due(&mut self, item: TaskId, role: &SessionRole, turn: Turn, now: Instant) -> Due {
        let rank = match turn {
            Turn::Rank(rank) => rank,
            // Not seen, so its wait is forgotten at the end of the pass.
            Turn::Unheard(ahead) => return Due::Unheard(ahead),
        };
        let thing = (item, role.clone());
        self.seen.insert(thing.clone());
        let since = *self.since.entry(thing).or_insert(now);
        let at = since + Placement::delay(rank);
        if at <= now { Due::Now } else { Due::At(at) }
    }

    /// What an agent starts of its `candidates` (each with this device's turn), taken in the
    /// order it takes them: the first, once it is due. Until then it waits for it, rather than
    /// fill its slot with something less urgent that this device ranks first. The rest count as
    /// seen, so their waits run meanwhile.
    fn choose(&mut self, candidates: Vec<(TaskId, SessionRole, Turn)>, now: Instant) -> Choice {
        let mut choice = Choice::Nothing;
        for (index, (item, role, turn)) in candidates.into_iter().enumerate() {
            let due = self.due(item, &role, turn, now);
            if index == 0 {
                choice = match due {
                    Due::Now => Choice::Start(item, role),
                    Due::At(at) => Choice::Wait(item, at),
                    Due::Unheard(ahead) => Choice::Hear(item, ahead),
                };
            }
        }
        choice
    }

    /// Forgets what was not seen since the last call.
    fn end_pass(&mut self) {
        let seen = std::mem::take(&mut self.seen);
        self.since.retain(|thing, _| seen.contains(thing));
    }
}

/// When a device may start a claimable thing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    Now,
    At(Instant),
    /// Once it has heard from this device, ranked ahead ([`Turn::Unheard`]).
    Unheard(DeviceKey),
}

/// What an agent does next ([`Waits::choose`]).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Choice {
    Start(TaskId, SessionRole),
    /// Its first candidate, this item, is due at this instant.
    Wait(TaskId, Instant),
    /// Its first candidate, this item, waits for this device to hear from this other device,
    /// ranked ahead, which the next pass looks at again.
    Hear(TaskId, DeviceKey),
    Nothing,
}

/// Starts agents on the ready items of a workforce for as long as the daemon runs and the
/// storage of the workforce does: whenever the log changes, and on a tick. After each turn, tells
/// the principal of what now waits on them.
pub(crate) async fn run_dispatcher(
    daemon: std::sync::Weak<Daemon>,
    workforce: WorkforceId,
    loaded: Arc<Loaded>,
) {
    dispatch_loop(&daemon, workforce, &loaded).await;
    // Its agents are not looked at any more, so they cannot be what a harness is at fault for,
    // nor what misses a sandbox.
    if let Some(strong) = daemon.upgrade() {
        strong.faults.note_sandbox(workforce, None);
        strong
            .faults
            .sync_unknown_harnesses(workforce, BTreeMap::new());
    }
}

async fn dispatch_loop(
    daemon: &std::sync::Weak<Daemon>,
    workforce: WorkforceId,
    loaded: &Arc<Loaded>,
) {
    let mut heads = loaded.storage.watch_heads();
    let mut arrived = loaded.commits.arrived.subscribe();
    let mut removal_shown = loaded.removal_notice.watch();
    let mut failed = FailedStarts::new();
    let mut checked = CheckedReviews::new();
    let mut waits = Waits::default();
    let (mut notifier, mut backdated) = match daemon.upgrade() {
        Some(strong) => (
            Notifier::load(&strong.workforce_directory(workforce), wf_store::now_ms()),
            strong.backdated.subscribe(),
        ),
        None => return,
    };
    loop {
        // The machine may have slept since the last pass.
        let Some(strong) = crate::caught_up(daemon, loaded).await else {
            return;
        };
        strong.faults.check_space(strong.launch.data_dir.root());
        let next = if strong.is_removed(loaded).await {
            strong.stop_as_removed(workforce, loaded).await;
            None
        } else {
            // Before anything starts on what a sync just brought.
            strong.end_lost_claims(workforce, loaded).await;
            strong
                .stop_sessions_ended_elsewhere(workforce, loaded)
                .await;
            let next = dispatch_once(
                &strong,
                workforce,
                loaded,
                &mut failed,
                &mut checked,
                &mut waits,
            )
            .await;
            notifier.announce(&strong, workforce, loaded).await;
            next
        };
        let tick = next.map_or(DISPATCH_TICK, |at| {
            at.saturating_duration_since(Instant::now())
                .min(DISPATCH_TICK)
        });
        tracing::debug!("dispatched: waiting for a change, or {tick:?}");
        let halted = async { strong.until_halted().await };
        tokio::select! {
            changed = heads.changed() => {
                if changed.is_err() {
                    return;
                }
                tracing::debug!("dispatching: the log changed");
            }
            _ = arrived.changed() => {
                tracing::debug!("dispatching: commits arrived");
            }
            _ = removal_shown.changed() => {
                tracing::debug!("dispatching: another device says this one was removed");
            }
            _ = backdated.changed() => {
                tracing::debug!("dispatching: the presence was backdated");
            }
            // Not to try it at once: the next pass waits until it is due.
            () = loaded.merges.failed() => {
                tracing::debug!("dispatching: a merge could not be made");
            }
            () = halted => return,
            () = tokio::time::sleep(tick) => {
                tracing::debug!("dispatching: {tick:?} passed");
            }
        }
    }
}

/// Queues what is ready to merge for the merge task, then gives every hosted auto agent with a
/// free slot a review first, then a blocker to supervise, then work to diagnose, and otherwise the
/// first item it may take. Whatever could not be started is tried again after
/// [`RETRY_FAILED_START`]. Nothing is started while the disk is full, and no agent of a harness
/// whose login lapsed or that cannot be reached until it is tried again, and no work while git
/// lacks what its commits name. What another device
/// ranks before this one waits its turn, and the agent with it ([`Waits::choose`]), and approved
/// work this device could not merge waits for its retry; returns when the first of those is due.
async fn dispatch_once(
    daemon: &Arc<Daemon>,
    workforce: WorkforceId,
    loaded: &Arc<Loaded>,
    failed: &mut FailedStarts,
    checked: &mut CheckedReviews,
    waits: &mut Waits,
) -> Option<Instant> {
    failed.retain(|_, at| at.elapsed() < RETRY_FAILED_START);
    let device = daemon.device();
    daemon
        .ensure_bare_repository(workforce, &loaded.storage)
        .await;
    let repository = daemon.bare_repository(workforce);
    let Ok((pending, finished, principal)) = daemon
        .read(loaded, move |state| {
            (
                state.pending_merges(),
                state.finished_reviews(),
                state.principal_of(&device),
            )
        })
        .await
    else {
        return None;
    };
    // A merge starts once the commit it merges is here.
    let commits: Vec<_> = pending.iter().map(|pending| pending.commit).collect();
    let missing = match tokio::task::spawn_blocking({
        let repository = repository.clone();
        move || GitCli::open(&repository)?.missing_commits(&commits)
    })
    .await
    {
        Ok(Ok(missing)) => missing,
        Ok(Err(error)) => {
            tracing::warn!(
                "could not tell which commits to merge are here: {}",
                crate::explain(&error)
            );
            return None;
        }
        Err(_) => return None,
    };
    // When the first thing that waits is due: a merge to try again, or a start for its rank.
    let mut next = None;
    daemon
        .faults
        .retain_cannot_merge(workforce, |item, commit| {
            pending.contains(&PendingMerge { item, commit })
        });
    let now_ms = wf_store::now_ms();
    for PendingMerge { item, commit } in pending
        .into_iter()
        .filter(|pending| !missing.contains(&pending.commit))
    {
        // Work that could not be merged is tried again at its time, not whenever the log changes.
        if let Some(retry_ms) = daemon.faults.merge_retry_ms(workforce, item, commit)
            && retry_ms > now_ms
        {
            let at = Instant::now() + Duration::from_millis(retry_ms - now_ms);
            next = Some(next.map_or(at, |next: Instant| next.min(at)));
            continue;
        }
        loaded.merges.push(MergeRequest {
            item,
            commit,
            because: None,
            attempt: Attempt::Retry,
        });
    }
    // Before a reviewer is started on work that no longer merges.
    if let Err(error) = daemon
        .check_offered_reviews(loaded, &repository, checked)
        .await
    {
        tracing::warn!(
            "could not check the offered reviews: {}",
            crate::explain(&error)
        );
    }
    for item in finished {
        let Some(principal) = principal else {
            continue;
        };
        if let Err(error) = daemon
            .move_task(loaded, principal, item, TaskState::Done, None, None)
            .await
        {
            tracing::warn!(
                "could not finish #{}: {}",
                item.short(),
                crate::explain(&error)
            );
        }
    }

    // An agent whose session would fail for what is wrong with the machine waits until it is
    // fine, or until it is time to try again whether it is.
    let now_ms = wf_store::now_ms();
    let Ok((auto_agents, unknown_harnesses, works_as)) = daemon
        .read(loaded, move |state| {
            (
                state
                    .auto_agents(device)
                    .into_iter()
                    .map(|(agent, definition)| (agent, definition.harness.clone()))
                    .collect::<Vec<_>>(),
                auto_agent_harnesses(state, device),
                state
                    .auto_agents(device)
                    .iter()
                    .any(|(_, definition)| definition.roles.contains(AgentRole::Work))
                    .then(|| state.history_config().attribution),
            )
        })
        .await
    else {
        return None;
    };
    sync_unknown_harnesses(daemon, workforce, unknown_harnesses);
    // What the machine config keeps from starting and resuming: the sandbox counts only where an
    // agent is to run. Once it is fine, what it held resumes before anything new starts.
    let to_run = !auto_agents.is_empty() || daemon.holds_sessions(loaded);
    let fault = if to_run {
        sandbox_fault(daemon, workforce, &auto_agents).await
    } else {
        None
    };
    daemon.faults.note_sandbox(workforce, fault);
    if !daemon.faults.config_holds() {
        daemon.resume_held_sessions(workforce, loaded).await;
    }
    // Work whose commits would fail does not start; the rest does.
    let missing = match works_as {
        Some(attribution) => missing_git_identity(attribution, repository.clone()).await,
        None => None,
    };
    daemon.faults.note_git_identity(workforce, missing);
    let agents: Vec<_> = auto_agents
        .into_iter()
        .filter(|(_, harness)| !daemon.faults.holds(harness, now_ms))
        .map(|(agent, _)| agent)
        .collect();
    // Items that wait for a commit to arrive or for their target; the next pass looks again.
    let mut waiting = BTreeSet::new();
    for agent in agents {
        loop {
            let skipped: BTreeSet<TaskId> = failed
                .keys()
                .filter(|(_, name)| *name == agent.name)
                .map(|(item, _)| *item)
                .chain(waiting.iter().copied())
                .collect();
            let candidate_of = agent.clone();
            let (presence, now_ms) = daemon.presence_now();
            let Ok(candidates) = daemon
                .read(loaded, move |state| {
                    let mut starts =
                        ranked_starts(state, device, &candidate_of, &skipped, &presence, now_ms);
                    if missing.is_some() {
                        starts.retain(|(_, role, _)| *role != SessionRole::Work);
                    }
                    starts
                })
                .await
            else {
                return None;
            };
            let (item, role) = match waits.choose(candidates, Instant::now()) {
                Choice::Start(item, role) => (item, role),
                Choice::Wait(item, at) => {
                    tracing::debug!("{} waits its turn for #{}", agent.name, item.short());
                    next = Some(next.map_or(at, |next: Instant| next.min(at)));
                    break;
                }
                Choice::Hear(item, ahead) => {
                    tracing::debug!(
                        "{} waits for #{} until this device hears from {}, ranked ahead",
                        agent.name,
                        item.short(),
                        ahead.fmt_short()
                    );
                    break;
                }
                Choice::Nothing => {
                    tracing::debug!("{} has nothing to start", agent.name);
                    break;
                }
            };
            let started = daemon
                .start_session(workforce, loaded, agent.name.clone(), item, role)
                .await;
            if let Err(SessionError::AwaitingCommit(commit)) = &started {
                tracing::info!(
                    "#{} waits for commit {} to arrive",
                    item.short(),
                    commit.short()
                );
                waiting.insert(item);
            } else if let Err(SessionError::AwaitingTarget(target)) = &started {
                tracing::info!("#{} waits for its target {target} to arrive", item.short());
                waiting.insert(item);
            } else if let Err(SessionError::MissingTarget(_)) = &started {
                // The inbox says so. The pass after the target came starts it.
                waiting.insert(item);
            } else if let Err(SessionError::NotCaughtUp) = &started {
                // The next pass catches up first.
                tracing::info!("the machine slept: #{} is not started yet", item.short());
                return Some(Instant::now());
            } else if let Err(error) = started {
                daemon.faults.note_space(
                    &format!("the start of {} on #{}", agent.name, item.short()),
                    &error,
                );
                failed.insert((item, agent.name.clone()), Instant::now());
                tracing::warn!(
                    "could not start {} on #{}: {}",
                    agent.name,
                    item.short(),
                    crate::explain(&error)
                );
            }
        }
    }
    waits.end_pass();
    next
}

/// The key that the git config of `<wf>/git` at `repository` lacks for agents to commit their work.
async fn missing_git_identity(
    attribution: AttributionConfig,
    repository: PathBuf,
) -> Option<&'static str> {
    let checked =
        tokio::task::spawn_blocking(move || ensure_git_identity(attribution, &repository)).await;
    match checked {
        Ok(Err(VcsError::NotConfigured { key, .. })) => Some(key),
        // Any other error of git is for the start to tell of.
        Ok(Ok(()) | Err(_)) | Err(_) => None,
    }
}

/// What is wrong with the sandbox of checks or of one of `agents`; none for a config that cannot be
/// read, which is a fault of its own.
async fn sandbox_fault(
    daemon: &Daemon,
    workforce: WorkforceId,
    agents: &[(AgentId, HarnessName)],
) -> Option<SandboxFault> {
    let config = daemon.machine_config().ok()?;
    if let Err(fault) = daemon.sandbox_of_checks(&config, workforce).await {
        return Some(fault);
    }
    for (agent, harness) in agents {
        if let Err(fault) = daemon
            .sandbox_of(&config, workforce, &agent.name, harness)
            .await
        {
            return Some(fault);
        }
    }
    None
}

/// What `agent` could start on this device, in the order it takes them, leaving out what is in
/// `skipped`, each with the turn of this device for it ([`Placement::turn`]): nothing when it has
/// no free slot; a review first, then a blocker to supervise, then work to diagnose, then the
/// items it may take. What only sessions whose lease expired hold is free to take over.
fn ranked_starts(
    state: &State,
    device: DeviceKey,
    agent: &AgentId,
    skipped: &BTreeSet<TaskId>,
    presence: &Presence,
    now_ms: u64,
) -> Vec<(TaskId, SessionRole, Turn)> {
    let expired = state.expired(device, presence, now_ms);
    let startable: Vec<_> = state
        .startable(device, agent, &expired)
        .into_iter()
        .filter(|(item, _)| !skipped.contains(item))
        .collect();
    if startable.is_empty() {
        return Vec::new();
    }
    let placement = state.placement(device, presence, now_ms);
    startable
        .into_iter()
        .map(|(item, role)| {
            let turn = placement.turn(item, &role, device, presence);
            (item, role, turn)
        })
        .collect()
}

/// The auto agents of this device with the harness each runs on.
fn auto_agent_harnesses(state: &State, device: DeviceKey) -> Vec<(HarnessName, AgentName)> {
    state
        .auto_agents(device)
        .into_iter()
        .map(|(agent, definition)| (definition.harness.clone(), agent.name))
        .collect()
}

/// Makes the harnesses that no command is known for, among the auto agents of `workforce` on
/// this device, machine faults.
fn sync_unknown_harnesses(
    daemon: &Daemon,
    workforce: WorkforceId,
    agent_harnesses: Vec<(HarnessName, AgentName)>,
) {
    let mut unknown: BTreeMap<HarnessName, Vec<AgentName>> = BTreeMap::new();
    for (harness, agent) in agent_harnesses {
        if daemon.harness_command(&harness).is_none() {
            unknown.entry(harness).or_default().push(agent);
        }
    }
    daemon.faults.sync_unknown_harnesses(workforce, unknown);
}

#[cfg(test)]
mod tests {
    use wf_core::id::EventId;
    use wf_core::placement::RANK_DELAY;

    use super::*;

    fn item(seed: u8) -> TaskId {
        EventId::of(&[seed]).into()
    }

    #[test]
    fn rank_0_starts_at_once_and_rank_r_waits_r_delays_from_when_it_was_first_seen() {
        let mut waits = Waits::default();
        let seen = Instant::now();
        assert_eq!(
            waits.due(item(1), &SessionRole::Work, Turn::Rank(0), seen),
            Due::Now
        );
        assert_eq!(
            waits.due(item(2), &SessionRole::Work, Turn::Rank(2), seen),
            Due::At(seen + RANK_DELAY * 2)
        );
        waits.end_pass();

        // Seen again later, it still counts from the first time.
        let later = seen + RANK_DELAY;
        assert_eq!(
            waits.due(item(2), &SessionRole::Work, Turn::Rank(2), later),
            Due::At(seen + RANK_DELAY * 2)
        );
        waits.end_pass();
        assert_eq!(
            waits.due(
                item(2),
                &SessionRole::Work,
                Turn::Rank(2),
                seen + RANK_DELAY * 2
            ),
            Due::Now
        );
    }

    #[test]
    fn a_thing_not_seen_in_a_pass_waits_again_from_when_it_is_seen_next() {
        let mut waits = Waits::default();
        let seen = Instant::now();
        let review = SessionRole::Review {
            commit: None,
            step: None,
        };
        waits.due(item(1), &review, Turn::Rank(1), seen);
        waits.due(item(1), &SessionRole::Work, Turn::Rank(1), seen);
        waits.end_pass();
        // A claim arrived for the review, so it is not seen in this pass.
        waits.due(item(1), &SessionRole::Work, Turn::Rank(1), seen);
        waits.end_pass();

        let again = seen + RANK_DELAY * 3;
        assert_eq!(
            waits.due(item(1), &review, Turn::Rank(1), again),
            Due::At(again + RANK_DELAY)
        );
        assert_eq!(
            waits.due(item(1), &SessionRole::Work, Turn::Rank(1), again),
            Due::Now
        );
    }

    #[test]
    fn a_device_that_has_not_heard_from_one_ranked_ahead_waits_its_rank_from_when_it_does() {
        let mut waits = Waits::default();
        let seen = Instant::now();
        let ahead = wf_core::identity::DeviceSigner::generate([1; 32]).key();
        let (unheard, other) = (item(1), item(2));
        let both = |turn| {
            vec![
                (unheard, SessionRole::Work, turn),
                (other, SessionRole::Work, Turn::Rank(0)),
            ]
        };
        // However long it waits, the agent waits with it.
        for later in [seen, seen + RANK_DELAY * 10] {
            assert_eq!(
                waits.choose(both(Turn::Unheard(ahead)), later),
                Choice::Hear(unheard, ahead)
            );
            waits.end_pass();
        }

        let heard = seen + RANK_DELAY * 11;
        assert_eq!(
            waits.choose(both(Turn::Rank(1)), heard),
            Choice::Wait(unheard, heard + RANK_DELAY)
        );
    }

    #[test]
    fn an_agent_waits_for_its_most_urgent_candidate_rather_than_start_a_later_one() {
        let mut waits = Waits::default();
        let seen = Instant::now();
        let (urgent, other) = (item(1), item(2));
        let both = || {
            vec![
                (urgent, SessionRole::Work, Turn::Rank(1)),
                (other, SessionRole::Work, Turn::Rank(0)),
            ]
        };
        let wait = Choice::Wait(urgent, seen + RANK_DELAY);
        assert_eq!(waits.choose(both(), seen), wait);
        waits.end_pass();
        assert_eq!(waits.choose(both(), seen + RANK_DELAY / 2), wait);
        waits.end_pass();
        assert_eq!(
            waits.choose(both(), seen + RANK_DELAY),
            Choice::Start(urgent, SessionRole::Work)
        );

        // Claimed by the device ahead, the urgent one is no candidate any more.
        let mut waits = Waits::default();
        assert_eq!(waits.choose(both(), seen), wait);
        waits.end_pass();
        assert_eq!(
            waits.choose(
                vec![(other, SessionRole::Work, Turn::Rank(0))],
                seen + RANK_DELAY / 2
            ),
            Choice::Start(other, SessionRole::Work)
        );
        assert_eq!(waits.choose(Vec::new(), seen), Choice::Nothing);
    }

    /// The founder's daemon announces only what waits on the founder: of two blockers, not the
    /// one that waits on the member `@grace`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_notifier_announces_only_what_waits_on_the_principal_of_its_device() {
        use wf_core::inbox::{InboxEntry, Waiting};
        use wf_core::testing::{blocker, create};

        use crate::notify::Notifier;

        let mut scene = super::super::testing::Scene::new().await;
        scene.machine_config("[notify]\ncommand = [\"true\"]\n");
        let founder = scene.fixture.founder_actor();
        let item: TaskId = scene
            .write(0, founder.clone(), create("work"))
            .await
            .id()
            .into();
        let to_grace = scene
            .write(0, founder.clone(), blocker(item, "@grace which crate?"))
            .await;
        let to_ada = scene
            .write(0, founder, blocker(item, "which version?"))
            .await;

        let directory = tempfile::tempdir().unwrap();
        Notifier::load(directory.path(), wf_store::now_ms())
            .announce(&scene.daemon, scene.fixture.workforce(), &scene.loaded)
            .await;
        let announced: Vec<InboxEntry> = serde_json::from_slice(
            &std::fs::read(directory.path().join("announced.json")).unwrap(),
        )
        .unwrap();
        let blocker_entry = |comment: &wf_core::event::Event| InboxEntry {
            item: item.into(),
            waiting: Waiting::Blocker {
                comment: comment.id().into(),
            },
        };
        assert_eq!(
            announced,
            [blocker_entry(&to_ada)],
            "not {:?}",
            blocker_entry(&to_grace)
        );
    }
}
