//! Keeping in touch with the other devices: one-shot rounds of syncing, and the loop that
//! repeats them while the daemon runs.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Notify, watch};
use tokio::task::{AbortHandle, JoinSet};
use tracing::instrument::WithSubscriber;
use wf_core::id::{EventId, WorkforceId};
use wf_core::identity::DeviceKey;
use wf_core::state::State;
use wf_net::{Exchange, HeadsTopic, Heard, NetError, Node, Route, SyncLog, heads_digest};

use crate::StorageHandle;

/// Even without news, ask the other devices how they are doing this often.
const PERIODIC_ROUND: Duration = Duration::from_secs(60);
/// Writes that follow each other closely are sent in one round.
const SETTLE: Duration = Duration::from_millis(300);
const FIRST_RETRY: Duration = Duration::from_secs(5);
const RETRY_ON_NEWS_AFTER: Duration = Duration::from_secs(1);
const LONGEST_RETRY: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSync {
    pub device: DeviceKey,
    pub label: String,
    pub outcome: PeerOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PeerOutcome {
    Synced {
        sent: usize,
        received: usize,
        rejected: usize,
        /// How the device was reached, if the connection had settled on a route.
        route: Option<Route>,
    },
    /// Nothing was synced, for this reason: the device could not be reached, refused, or runs
    /// another version of wf.
    NoAnswer(String),
}

impl PeerSync {
    fn from_result(device: DeviceKey, label: String, result: Result<Exchange, NetError>) -> Self {
        let outcome = match result {
            Ok(Exchange { report, route }) => PeerOutcome::Synced {
                sent: report.sent,
                received: report.applied,
                rejected: report.rejected,
                route,
            },
            Err(error) => PeerOutcome::NoAnswer(crate::explain(&error)),
        };
        Self {
            device,
            label,
            outcome,
        }
    }

    pub fn reached(&self) -> bool {
        matches!(self.outcome, PeerOutcome::Synced { .. })
    }
}

/// The other bound devices of the workforce.
pub fn peers_of(state: &State, own: DeviceKey) -> Vec<DeviceKey> {
    state
        .devices()
        .map(|info| info.device)
        .filter(|device| *device != own)
        .collect()
}

/// Whether the workforce needs the network: another device is bound, or one may join with an
/// open invite.
pub fn needs_network(state: &State, own: DeviceKey, now_ms: u64) -> bool {
    !peers_of(state, own).is_empty() || state.has_open_invite(now_ms)
}

/// How far a daemon got with catching up since its listening last broke off.
#[derive(Clone, Debug, PartialEq, Eq)]
enum FirstSyncs {
    /// Of the devices tried since, whether each was reached.
    Tried(BTreeMap<DeviceKey, bool>),
    /// It heard what it could, or waited as long as it may.
    CaughtUp,
    /// This machine has no network endpoint, so nobody can ever be reached.
    NoEndpoint,
}

impl FirstSyncs {
    /// Whether this daemon has heard what it can from `others`: each was tried and one at least was
    /// reached, which has what the rest told it. With none reached, the network may still be on its way
    /// up, as after the machine starts or wakes, and the devices are tried again.
    fn heard_from(&self, others: &[DeviceKey]) -> bool {
        match self {
            Self::CaughtUp | Self::NoEndpoint => true,
            Self::Tried(tried) => {
                let reached = |device| tried.get(device) == Some(&true);
                others.is_empty()
                    || (others.iter().all(|device| tried.contains_key(device))
                        && others.iter().any(reached))
            }
        }
    }
}

/// What [`CatchUp`] is at: the first syncs after this many breaks of the daemon's listening
/// ([`wf_core::claims::Listener::breaks`]).
#[derive(Debug)]
struct Progress {
    breaks: u64,
    first_syncs: FirstSyncs,
}

/// Catching up with the other devices of a workforce, as the daemon starts and again after each
/// break of its listening, as over a sleep of the machine: until it has, the log here may be long
/// out of date, so the daemon neither resumes nor starts sessions.
#[derive(Clone, Debug)]
pub(crate) struct CatchUp {
    progress: Arc<watch::Sender<Progress>>,
}

impl CatchUp {
    /// Of a workforce loaded after `breaks` breaks, not caught up yet.
    pub(crate) fn new(breaks: u64) -> Self {
        Self {
            progress: Arc::new(watch::Sender::new(Progress {
                breaks,
                first_syncs: FirstSyncs::Tried(BTreeMap::new()),
            })),
        }
    }

    /// The break it catches up after, to name in [`CatchUp::tried`] for a sync that begins now.
    pub(crate) fn breaks(&self) -> u64 {
        self.progress.borrow().breaks
    }

    /// Whether it has caught up since the last of `breaks` breaks.
    pub(crate) fn is_done(&self, breaks: u64) -> bool {
        let progress = self.progress.borrow();
        match progress.first_syncs {
            FirstSyncs::NoEndpoint => true,
            FirstSyncs::CaughtUp => progress.breaks == breaks,
            FirstSyncs::Tried(_) => false,
        }
    }

    /// Waits until it catches up after a later break than `breaks`.
    async fn until_after(&self, breaks: u64) {
        let mut progress = self.progress.subscribe();
        // The sender is `self`'s, so it is not gone.
        let _ = progress.wait_for(|progress| progress.breaks > breaks).await;
    }

    /// Notes that a sync with `device` that began after `breaks` breaks ended, and whether the
    /// device was reached. One from before a later break says nothing about what came during it.
    pub(crate) fn tried(&self, breaks: u64, device: DeviceKey, reached: bool) {
        self.progress.send_if_modified(|progress| {
            if progress.breaks != breaks {
                return false;
            }
            match &mut progress.first_syncs {
                FirstSyncs::CaughtUp | FirstSyncs::NoEndpoint => false,
                FirstSyncs::Tried(tried) => {
                    let known = tried.get(&device).copied();
                    let now = known == Some(true) || reached;
                    tried.insert(device, now);
                    known != Some(now)
                }
            }
        });
    }

    pub(crate) fn no_endpoint(&self) {
        self.progress
            .send_modify(|progress| progress.first_syncs = FirstSyncs::NoEndpoint);
    }

    /// Has the devices synced with anew if the listening broke off since it last caught up.
    fn begin(&self, breaks: u64) {
        self.progress.send_if_modified(|progress| {
            if progress.breaks >= breaks {
                return false;
            }
            progress.breaks = breaks;
            match progress.first_syncs {
                FirstSyncs::NoEndpoint => {}
                FirstSyncs::Tried(_) | FirstSyncs::CaughtUp => {
                    progress.first_syncs = FirstSyncs::Tried(BTreeMap::new());
                }
            }
            true
        });
    }

    /// Waits until the daemon on `own`, whose listening broke off `breaks` times, has heard since
    /// then what it can from the other devices of the workforce in `storage`, for `at_most`.
    /// Returns at once when it already has.
    pub(crate) async fn run(
        &self,
        breaks: u64,
        storage: &StorageHandle,
        own: DeviceKey,
        at_most: Duration,
    ) {
        let others = || async move {
            let others = storage.with(move |replica| peers_of(replica.state(), own));
            others.await.ok()
        };
        self.run_with(breaks, others, storage.watch_heads(), at_most)
            .await;
    }

    /// Like [`CatchUp::run`], with the other devices from `others`, which may change with `heads`;
    /// `None` once the log is closed.
    async fn run_with<Others>(
        &self,
        breaks: u64,
        others: impl Fn() -> Others,
        mut heads: watch::Receiver<BTreeSet<EventId>>,
        at_most: Duration,
    ) where
        Others: Future<Output = Option<Vec<DeviceKey>>>,
    {
        self.begin(breaks);
        let mut progress = self.progress.subscribe();
        match progress.borrow_and_update().first_syncs {
            FirstSyncs::CaughtUp | FirstSyncs::NoEndpoint => return,
            FirstSyncs::Tried(_) => {}
        }
        tracing::debug!("catching up with the other devices, after {breaks} breaks");
        let heard = async {
            loop {
                let Some(others) = others().await else {
                    return;
                };
                if progress.borrow_and_update().first_syncs.heard_from(&others) {
                    return;
                }
                tokio::select! {
                    _ = progress.changed() => {}
                    changed = heads.changed() => {
                        if changed.is_err() {
                            return;
                        }
                    }
                }
            }
        };
        if tokio::time::timeout(at_most, heard).await.is_err() {
            tracing::info!("no other device was reached within {at_most:?}: going on without");
        }
        self.progress.send_if_modified(|progress| {
            let over =
                progress.breaks == breaks && matches!(progress.first_syncs, FirstSyncs::Tried(_));
            if over {
                progress.first_syncs = FirstSyncs::CaughtUp;
            }
            over
        });
    }
}

/// Syncs `workforce` with each of `peers` at once. `peers` pairs a device with how to call it.
pub async fn sync_all<L>(
    node: &Arc<Node<L>>,
    workforce: WorkforceId,
    peers: Vec<(DeviceKey, String)>,
) -> Vec<PeerSync>
where
    L: SyncLog + Clone + 'static,
{
    let mut tasks = JoinSet::new();
    for (index, (device, label)) in peers.into_iter().enumerate() {
        let node = Arc::clone(node);
        tasks.spawn(
            async move {
                let result = match wf_net::endpoint_id(device) {
                    Ok(peer) => node.sync_with(workforce, peer).await,
                    Err(error) => Err(error),
                };
                (index, PeerSync::from_result(device, label, result))
            }
            .with_current_subscriber(),
        );
    }
    let mut results = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, result)) = joined {
            results.push((index, result));
        }
    }
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

/// When to try an unreachable device again: later and later, up to a few minutes.
#[derive(Default)]
pub(crate) struct Backoff {
    failures: u32,
    retry_at: Option<Instant>,
}

impl Backoff {
    pub(crate) fn record(&mut self, reached: bool, now: Instant) {
        if reached {
            *self = Self::default();
            return;
        }
        self.failures = self.failures.saturating_add(1);
        let delay = FIRST_RETRY
            .saturating_mul(1u32 << self.failures.min(10).saturating_sub(1))
            .min(LONGEST_RETRY);
        self.retry_at = Some(now + delay);
    }

    /// Leaves it alone for the longest time there is: for what failed everywhere.
    pub(crate) fn wait_longest(&mut self, now: Instant) {
        self.retry_at = Some(now + LONGEST_RETRY);
    }

    /// How long to wait before the next attempt: until the retry time of a device that failed,
    /// and a periodic round otherwise.
    pub(crate) fn wait(&self, now: Instant) -> Duration {
        self.retry_at
            .map_or(PERIODIC_ROUND, |at| at.saturating_duration_since(now))
    }

    /// Whether it is time to try again.
    pub(crate) fn is_due(&self, now: Instant) -> bool {
        self.retry_at.is_none_or(|at| at <= now)
    }
}

/// Keeps one device in sync: right away, whenever the heads here change and a minute after the
/// last time. A device that cannot be reached is left alone for longer each time, unless it
/// announces itself over gossip. After a sleep of this machine it is synced with at once, and a sync
/// that the sleep cut off is given up.
async fn keep_in_sync(
    node: Arc<Node<StorageHandle>>,
    workforce: WorkforceId,
    storage: StorageHandle,
    device: DeviceKey,
    catch_up: CatchUp,
    kick: Arc<Notify>,
) {
    let mut heads = storage.watch_heads();
    let mut backoff = Backoff::default();
    loop {
        let attempted = Instant::now();
        let label = peer_label_of(&storage, device).await;
        let breaks = catch_up.breaks();
        let results = tokio::select! {
            results = sync_all(&node, workforce, vec![(device, label)]) => results,
            () = catch_up.until_after(breaks) => {
                backoff = Backoff::default();
                continue;
            }
        };
        let reached = results.iter().all(PeerSync::reached);
        catch_up.tried(breaks, device, reached);
        backoff.record(reached, Instant::now());
        let mut retry_at = Instant::now() + backoff.wait(Instant::now());
        loop {
            tokio::select! {
                _ = kick.notified() => {
                    backoff = Backoff::default();
                    break;
                }
                () = catch_up.until_after(breaks) => {
                    backoff = Backoff::default();
                    break;
                }
                changed = heads.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    tokio::time::sleep(SETTLE).await;
                    heads.borrow_and_update();
                    // A device that answered gets another round at once, since what changed may
                    // be what it lacks. One that was out of reach a moment ago gets it once that
                    // was not just now.
                    if reached {
                        break;
                    }
                    retry_at = retry_at.min(attempted + RETRY_ON_NEWS_AFTER);
                }
                _ = tokio::time::sleep_until(retry_at.into()) => break,
            }
        }
    }
}

/// Keeps a workforce in touch with its other devices: one task per device, gossip to announce
/// our heads and to hear theirs.
pub async fn run_peer_loop(
    node: Arc<Node<StorageHandle>>,
    workforce: WorkforceId,
    storage: StorageHandle,
    catch_up: CatchUp,
) {
    let mut heads = storage.watch_heads();
    let own = node.device();
    let mut syncers: BTreeMap<DeviceKey, (Arc<Notify>, AbortHandle)> = BTreeMap::new();
    let mut tasks = JoinSet::new();
    let mut topic: Option<HeadsTopic> = None;
    loop {
        let Ok(devices) = storage
            .with(move |replica| peers_of(replica.state(), own))
            .await
        else {
            return;
        };
        syncers.retain(|device, (_, task)| {
            let still_bound = devices.contains(device);
            if !still_bound {
                task.abort();
            }
            still_bound
        });
        for device in &devices {
            syncers.entry(*device).or_insert_with(|| {
                let kick = Arc::new(Notify::new());
                let task = tasks.spawn(
                    keep_in_sync(
                        Arc::clone(&node),
                        workforce,
                        storage.clone(),
                        *device,
                        catch_up.clone(),
                        Arc::clone(&kick),
                    )
                    .with_current_subscriber(),
                );
                (kick, task)
            });
        }
        match &topic {
            Some(topic) => {
                let _ = topic.join(&devices).await;
            }
            None => topic = node.heads_topic(&workforce, &devices).await.ok(),
        }
        let current = heads.borrow().clone();
        if let Some(topic) = &topic {
            let _ = topic.announce(&current).await;
        }

        loop {
            tokio::select! {
                changed = heads.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    tokio::time::sleep(SETTLE).await;
                    heads.borrow_and_update();
                    break;
                }
                _ = tokio::time::sleep(PERIODIC_ROUND) => break,
                heard = next_heard(&mut topic) => {
                    let Some(heard) = heard else {
                        topic = None;
                        break;
                    };
                    let Some((kick, _)) = syncers.get(&heard.device) else {
                        continue;
                    };
                    storage.hear(heard.device);
                    if heard.digest != heads_digest(&heads.borrow()) {
                        kick.notify_one();
                    }
                }
            }
        }
    }
}

async fn next_heard(topic: &mut Option<HeadsTopic>) -> Option<Heard> {
    match topic {
        Some(topic) => topic.heard.recv().await,
        None => std::future::pending().await,
    }
}

async fn peer_label_of(storage: &StorageHandle, device: DeviceKey) -> String {
    storage
        .with(move |replica| peer_label(replica.state(), device))
        .await
        .unwrap_or_else(|_| device.fmt_short())
}

/// What `device` is called: its profile's name, or its short key.
pub(crate) fn peer_label(state: &State, device: DeviceKey) -> String {
    let name = state
        .devices()
        .find(|info| info.device == device)
        .and_then(|info| info.profile.map(|profile| profile.name.clone()));
    name.unwrap_or_else(|| device.fmt_short())
}

#[cfg(test)]
mod tests {
    use wf_core::testing::Fixture;

    use super::*;

    #[test]
    fn waiting_is_a_periodic_round_until_a_failure_sets_a_retry_time() {
        let now = Instant::now();
        let mut backoff = Backoff::default();
        assert_eq!(backoff.wait(now), PERIODIC_ROUND);
        backoff.record(false, now);
        assert_eq!(backoff.wait(now), FIRST_RETRY);
        assert_eq!(backoff.wait(now + FIRST_RETRY * 2), Duration::ZERO);
    }

    const AT_MOST: Duration = Duration::from_secs(20);

    /// How long a daemon that starts catches up with `devices` when `tried` are the syncs that end,
    /// each at its second, with a device by its index.
    async fn catches_up_in(devices: &[DeviceKey], tried: &[(u64, usize, bool)]) -> Duration {
        catches_up_after(&CatchUp::new(0), 0, devices, tried).await
    }

    /// Like [`catches_up_in`], for a daemon whose listening broke off `breaks` times.
    async fn catches_up_after(
        catch_up: &CatchUp,
        breaks: u64,
        devices: &[DeviceKey],
        tried: &[(u64, usize, bool)],
    ) -> Duration {
        let others = || std::future::ready(Some(devices.to_vec()));
        let (_heads, watched) = watch::channel(BTreeSet::new());
        let started = tokio::time::Instant::now();
        let syncs = async {
            for (at_s, device, reached) in tried {
                tokio::time::sleep_until(started + Duration::from_secs(*at_s)).await;
                catch_up.tried(breaks, devices[*device], *reached);
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = catch_up.run_with(breaks, others, watched, AT_MOST) => {}
            () = syncs => {}
        }
        started.elapsed()
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_catches_up_again_after_each_sleep_and_only_then() {
        let others = [Fixture::new(2).devices[0].key()];
        let seconds = Duration::from_secs;
        let catch_up = CatchUp::new(0);
        assert_eq!(
            catches_up_after(&catch_up, 0, &others, &[(1, 0, true)]).await,
            seconds(1)
        );
        assert_eq!(
            catches_up_after(&catch_up, 0, &others, &[]).await,
            Duration::ZERO,
            "it has not slept since"
        );
        assert_eq!(
            catches_up_after(&catch_up, 1, &others, &[(3, 0, true)]).await,
            seconds(3),
            "it slept"
        );
        assert_eq!(
            catches_up_after(&catch_up, 2, &others, &[]).await,
            AT_MOST,
            "it woke offline"
        );
        assert_eq!(
            catches_up_after(&catch_up, 2, &others, &[]).await,
            Duration::ZERO,
            "it goes on without the others until it sleeps again"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_sync_from_before_a_sleep_does_not_count_after_it() {
        let others = [Fixture::new(2).devices[0].key()];
        let catch_up = CatchUp::new(0);
        let before = catch_up.breaks();
        let (_heads, watched) = watch::channel(BTreeSet::new());
        let started = tokio::time::Instant::now();
        let woken = async {
            catch_up.until_after(before).await;
            catch_up.tried(before, others[0], true);
            tokio::time::sleep(Duration::from_secs(4)).await;
            catch_up.tried(catch_up.breaks(), others[0], true);
        };
        tokio::join!(
            catch_up.run_with(
                1,
                || std::future::ready(Some(others.to_vec())),
                watched,
                AT_MOST
            ),
            woken
        );
        assert_eq!(started.elapsed(), Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn a_machine_without_a_network_endpoint_does_not_wait_after_a_sleep_either() {
        let others = [Fixture::new(2).devices[0].key()];
        let catch_up = CatchUp::new(0);
        catch_up.no_endpoint();
        for breaks in [0, 1] {
            assert_eq!(
                catches_up_after(&catch_up, breaks, &others, &[]).await,
                Duration::ZERO
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_daemon_catches_up_with_the_devices_it_can_reach_and_not_for_longer_than_its_limit() {
        assert_eq!(catches_up_in(&[], &[]).await, Duration::ZERO, "alone");

        let others = [0, 1].map(|index| Fixture::new(2).devices[index].key());
        let seconds = Duration::from_secs;
        assert_eq!(
            catches_up_in(&others, &[(1, 0, true), (2, 1, false)]).await,
            seconds(2),
            "every device was tried, and one was reached"
        );
        assert_eq!(
            catches_up_in(&others, &[(0, 0, false), (0, 1, false), (5, 1, true)]).await,
            seconds(5),
            "the network came up later"
        );
        assert_eq!(
            catches_up_in(&others, &[(0, 0, false), (0, 1, false)]).await,
            AT_MOST,
            "the machine is offline"
        );
    }

    #[test]
    fn unreachable_devices_are_retried_later_each_time() {
        let now = Instant::now();
        let mut backoff = Backoff::default();
        backoff.record(false, now);
        let first = backoff.wait(now);
        backoff.record(false, now);
        let second = backoff.wait(now);
        assert_eq!(first, FIRST_RETRY);
        assert_eq!(second, FIRST_RETRY * 2);
        for _ in 0..20 {
            backoff.record(false, now);
        }
        assert_eq!(backoff.wait(now), LONGEST_RETRY);
        backoff.record(true, now);
        assert_eq!(backoff.wait(now), PERIODIC_ROUND);
    }
}
