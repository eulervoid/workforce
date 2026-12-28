//! The daemon: one per machine, one device key and one iroh endpoint, serving every workforce
//! stored on it. It owns the replicas, answers sync and join from other devices, keeps in touch
//! with them, and serves the replica to the CLI over a unix socket.

pub mod caches;
pub mod caller;
pub mod client;
pub mod command;
mod commits;
pub mod data_dir;
pub mod decide;
mod domains;
mod environment;
pub mod failure;
mod faults;
pub mod founding;
mod git_service;
mod inherit;
mod judges;
mod kept;
mod keyed_locks;
mod live_diff;
pub mod machine_config;
mod notify;
mod open_files;
mod panics;
mod peers;
mod permissions;
mod processes;
pub mod proto;
mod query;
mod removed;
mod runner;
pub mod sandbox;
mod scrub;
mod server;
mod space;
mod storage;
mod transcript_copy;

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::net::UnixListener;
use tracing::instrument::WithSubscriber;
use wf_core::claims::{Listener, Presence};
use wf_core::event::{DeviceProfile, Event, EventBody, MemberAccepted};
use wf_core::id::{HashId, SessionId, WorkforceId};
use wf_core::identity::{DeviceSigner, Signed};
use wf_core::invite::InviteCode;
use wf_core::remedy::Remedy;
use wf_net::{NetError, Network, Node};
use wf_store::{ForkError, HistorySource, OpenError, RedbStore, Replica};

pub use data_dir::DataDir;
pub use failure::{Failure, explain, remedy_of};
pub use faults::{
    CannotMerge, ConfigAtFault, ConfigFault, ForgeUnusable, HarnessAtFault, MERGE_RETRY_MAX,
    MachineFaults, MissingTarget, NoGitIdentity, OriginUnreachable, OutOfSpace, PushNotOnOrigin,
    RETRY_HARNESS, Retry, RewrittenOrigin, UnrelatedTarget,
};
pub use git_service::{FetchError, build_joined_repository, run_git_bridge};
pub use kept::{
    FaultNotice, PullRequestView, Said, cannot_merge_notice, cannot_merge_to_do, cannot_merge_what,
    in_review, lost_push_notice, machine_fault_notices, missing_target_notice,
    push_not_on_origin_notice, rewritten_origin_notice, unrelated_target_notice, waiting_at_origin,
};
pub use open_files::raise_open_file_limit;
pub use panics::{Panics, watch_panics};
pub use peers::{PeerOutcome, PeerSync, peers_of, sync_all};
pub use removed::RemovalNotice;
pub use runner::{
    AutoMerge, MergeProgress, MergeStep, SessionError, copy_session_record, ensure_git_identity,
    session_continues, session_model,
};
pub use storage::{SharedListener, StorageClosed, StorageHandle, listen_from_now};

/// The file in the directory of a workforce that said where its repository was on this machine,
/// before wf had a bare repository of its own. A daemon that finds it makes the bare repository
/// from that repository once, and removes the file.
const LEGACY_REPOSITORY_FILE: &str = "repository";

/// Spawns `task` logging where its caller logs, so that a daemon run with a log of its own, as
/// each daemon of the tests is, keeps everything its tasks log in it.
pub(crate) fn spawn<F>(task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(task.with_current_subscriber())
}

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("a daemon is already listening on {0}")]
    AlreadyRunning(PathBuf),
    #[error("socket {path}")]
    Socket {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Net(#[from] NetError),
    #[error("workforce {} is not stored on this machine", .0.short())]
    UnknownWorkforce(WorkforceId),
    #[error(transparent)]
    Open(#[from] OpenError),
    #[error(transparent)]
    Fork(#[from] ForkError),
    #[error(transparent)]
    StorageClosed(#[from] StorageClosed),
    #[error(transparent)]
    Founding(#[from] founding::FoundingError),
    /// Why each device the invite names could not let this one join.
    #[error("could not join through any device of the invite: {0}")]
    JoinFailed(String),
    #[error("{path}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

impl DaemonError {
    /// What to do about it, if there is something.
    pub fn remedy(&self) -> Option<Remedy> {
        match self {
            Self::UnknownWorkforce(_) => Some(Remedy::run(
                "join it with an invite from a device that has it, which `wf invite device` makes",
                "wf join <code>",
            )),
            Self::Open(error) => error.remedy(),
            Self::Founding(error) => error.remedy(),
            Self::AlreadyRunning(_)
            | Self::Socket { .. }
            | Self::Net(_)
            | Self::Fork(_)
            | Self::StorageClosed(_)
            | Self::JoinFailed(_)
            | Self::Io { .. } => None,
        }
    }
}

/// What a daemon is started with: where it keeps its data and listens, and what it runs for agents.
pub struct Launch {
    /// Holds one directory per workforce, named by its id.
    pub data_dir: DataDir,
    pub socket: PathBuf,
    pub network: Network,
    /// Commands for harnesses, in place of the ones wf knows by name. Tests start fake agents
    /// this way.
    pub harnesses: BTreeMap<wf_core::name::HarnessName, wf_harness::AcpAgentConfig>,
    /// The machine config, read for each permission request. `None` uses the defaults.
    pub machine_config: Option<PathBuf>,
    /// The `wf` binary agents run. The daemon copies it to `<data>/bin/wf` when it starts and
    /// puts that directory first on the agents' `PATH`, so rebuilding or upgrading `wf` does not
    /// change what running agents call. `None` leaves `PATH` as it is.
    pub wf_binary: Option<PathBuf>,
    pub intervals: Intervals,
    /// Where nono, its profiles and the logins it is given are.
    pub machine: wf_nono::Machine,
}

/// How often the daemon looks for what happens on this machine without anything telling it. What
/// `wf` does it is told of, and acts on at once.
#[derive(Clone, Copy, Debug)]
pub struct Intervals {
    /// For a push to the target of `<wf>/git` that no `wf` made, such as a plain `git push wf`.
    pub look_for_pushes: std::time::Duration,
    /// For the commits an agent made during its turn, which are copied into `<wf>/git` for
    /// whoever looks at its work.
    pub import_commits: std::time::Duration,
    /// For what is new in a transcript of another device that the principal follows.
    pub ask_for_transcripts: std::time::Duration,
    /// For whether approved work that could not be merged, as when its signer failed, can be now:
    /// the first wait, which doubles after each failure up to [`MERGE_RETRY_MAX`].
    pub retry_merge: std::time::Duration,
    /// For the targets at the origin and what became of the pull requests there, in merge mode
    /// `origin`.
    pub ask_origin: std::time::Duration,
    /// For the other devices as the daemon starts and after its machine slept: how long it waits at
    /// most to reach one of them before it resumes and starts sessions, as when this machine is offline.
    pub catch_up: std::time::Duration,
}

impl Default for Intervals {
    fn default() -> Self {
        Self {
            look_for_pushes: std::time::Duration::from_secs(5),
            import_commits: std::time::Duration::from_secs(3),
            ask_for_transcripts: std::time::Duration::from_secs(1),
            retry_merge: std::time::Duration::from_secs(10),
            ask_origin: std::time::Duration::from_secs(60),
            // Time for a second and a third try at a device, when the network comes up only after
            // the daemon or the wake.
            catch_up: std::time::Duration::from_secs(20),
        }
    }
}

pub(crate) struct Loaded {
    pub(crate) storage: StorageHandle,
    pub(crate) catch_up: peers::CatchUp,
    /// What another device showed of the removal of this machine.
    pub(crate) removal_notice: RemovalNotice,
    pub(crate) merges: runner::MergeQueue,
    /// In merge mode `origin`, the open pull requests this device follows.
    pub(crate) pull_requests: runner::PullRequests,
    pub(crate) commits: commits::Commits,
    /// Held by whatever writes the refs of items in the bare repository (`wf/<item>` and the work
    /// set apart): the refs pass, imports and starts. The refs pass reads the log only once it
    /// holds it, so it never acts on a state older than a write before it. Only the refs pass
    /// removes them.
    pub(crate) task_refs: tokio::sync::Mutex<()>,
    pub(crate) targets: runner::TargetBranches,
    /// The follower of the pull requests asks the forge at once, as its next tick would.
    pub(crate) ask_forge: tokio::sync::Notify,
    /// `<wf>/git`, kept once it is opened: opening it runs git.
    pub(crate) bare: std::sync::OnceLock<wf_vcs::GitCli>,
    /// The sessions an earlier daemon left live that wait for the machine config to be fixed
    /// before they resume, rather than end for it.
    pub(crate) unresumed: std::sync::Mutex<std::collections::BTreeSet<wf_core::id::SessionId>>,
}

/// Serves the workforce to its other devices and keeps in sync with them, from when it first has
/// another device or an open invite.
async fn go_online_when_needed(
    daemon: std::sync::Weak<Daemon>,
    id: WorkforceId,
    storage: StorageHandle,
    catch_up: peers::CatchUp,
    notice: RemovalNotice,
) {
    let Some((own, mut halted)) = daemon
        .upgrade()
        .map(|daemon| (daemon.device(), daemon.halted.subscribe()))
    else {
        return;
    };
    let mut heads = storage.watch_heads();
    let mut said_offline = false;
    loop {
        let needed = storage
            .with(move |replica| peers::needs_network(replica.state(), own, wf_store::now_ms()))
            .await;
        match needed {
            Ok(true) => break,
            Ok(false) if !said_offline => {
                tracing::info!("workforce {id} stays offline until another device may join");
                said_offline = true;
            }
            Ok(false) => {}
            Err(StorageClosed) => return,
        }
        tokio::select! {
            changed = heads.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = halted.wait_for(|halted| *halted) => return,
        }
    }
    let Some(daemon) = daemon.upgrade() else {
        return;
    };
    let started = tokio::select! {
        biased;
        _ = halted.wait_for(|halted| *halted) => return,
        started = daemon.node() => started,
    };
    let node = match started {
        Ok(node) => node,
        Err(error) => {
            tracing::warn!("workforce {id} stays offline: {}", crate::explain(&error));
            catch_up.no_endpoint();
            return;
        }
    };
    daemon.serve_on(&node, id, &storage);
    drop(daemon);
    // The loop holds the store open, so it ends with the endpoint, which a daemon that halts closes
    // last: the others still get what its sessions wrote as they stopped.
    let closed = node.endpoint().closed();
    tokio::select! {
        _ = closed => {}
        () = peers::run_peer_loop(node, id, storage, catch_up, notice) => {}
    }
}

/// Copies `binary` to `<directory>/wf`. Through a rename, so an agent that runs the old copy at
/// that moment keeps it. Not a hard link: in the tests, macOS killed runs of the binary while
/// daemons linked it.
fn install_wf(binary: &Path, directory: &Path) -> Result<(), DaemonError> {
    let io = |path: &Path| {
        let path = path.to_path_buf();
        move |source| DaemonError::Io { path, source }
    };
    std::fs::create_dir_all(directory).map_err(io(directory))?;
    let staged = directory.join(".wf.new");
    std::fs::copy(binary, &staged).map_err(io(binary))?;
    let installed = directory.join("wf");
    std::fs::rename(&staged, &installed).map_err(io(&installed))
}

/// Workforces created or joined while the daemon runs are picked up this often.
const RESCAN_EVERY: std::time::Duration = std::time::Duration::from_secs(10);
/// How long the accept loop waits after the socket fails to accept.
const ACCEPT_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(250);
/// How long a halting daemon waits for its checks to stop: what a check started is killed at once,
/// so only a run that hangs outside its command, as on a mount that hangs, takes this long.
const CHECKS_HALT_GRACE: std::time::Duration = std::time::Duration::from_secs(10);
/// How long a halting daemon waits for its endpoint to close: the other devices are told, and iroh
/// waits about 3 s for one that does not answer.
const ENDPOINT_CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How often the daemon notes that it listens: well within the longest pause that does not count as
/// a sleep of the machine ([`Listener::listen`]).
const NOTE_LISTENING_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

/// Notes that the daemon listens to the other devices, so that a sleep of the machine shows as a
/// pause of these notes.
async fn keep_listening(daemon: std::sync::Weak<Daemon>) {
    loop {
        tokio::time::sleep(NOTE_LISTENING_EVERY).await;
        let Some(daemon) = daemon.upgrade() else {
            return;
        };
        if *daemon.halted.borrow() {
            return;
        }
        daemon.listener().listen(wf_store::now_ms());
    }
}

/// The daemon, once it has caught up with the other devices of the workforce in `loaded` since it
/// started and since its machine last slept; at once when it has. What the others did meanwhile,
/// such as ending its sessions or finishing a task, comes before what it starts itself. `None` when
/// it halted or is gone.
pub(crate) async fn caught_up(
    daemon: &std::sync::Weak<Daemon>,
    loaded: &Loaded,
) -> Option<Arc<Daemon>> {
    loop {
        // Not held while it waits, so that it can go.
        let (breaks, own, at_most, mut halted) = {
            let daemon = daemon.upgrade()?;
            (
                daemon.listening_breaks(),
                daemon.device(),
                daemon.launch.intervals.catch_up,
                daemon.halted.subscribe(),
            )
        };
        tokio::select! {
            biased;
            _ = halted.wait_for(|halted| *halted) => return None,
            () = loaded.catch_up.run(breaks, &loaded.storage, own, at_most) => {}
        }
        let daemon = daemon.upgrade()?;
        // A machine that wakes for a moment only may have slept again meanwhile.
        if daemon.listening_breaks() == breaks {
            return Some(daemon);
        }
    }
}

async fn rescan(daemon: std::sync::Weak<Daemon>) {
    loop {
        tokio::time::sleep(RESCAN_EVERY).await;
        let Some(daemon) = daemon.upgrade() else {
            return;
        };
        if *daemon.halted.borrow() {
            return;
        }
        daemon.load_stored_workforces().await;
    }
}

/// Looks for the history of a fork among the workforces this daemon has loaded.
struct ParentHistory(std::sync::Weak<Daemon>);

impl HistorySource for ParentHistory {
    fn history_behind(
        &self,
        parent: WorkforceId,
        wanted: &std::collections::BTreeSet<wf_core::id::EventId>,
    ) -> Vec<Event> {
        let Some(loaded) = self
            .0
            .upgrade()
            .and_then(|daemon| daemon.loaded_workforce(&parent))
        else {
            return Vec::new();
        };
        let wanted = wanted.clone();
        loaded
            .storage
            .with_blocking(move |replica| HistorySource::history_behind(&*replica, parent, &wanted))
            .unwrap_or_default()
    }
}

/// Which writes of events a test has fail.
type WriteMatcher = fn(&EventBody) -> bool;

pub struct Daemon {
    launch: Launch,
    device: DeviceSigner,
    /// Started when a workforce first needs the network, so that a workforce on one device never
    /// goes online.
    node: tokio::sync::OnceCell<Arc<Node<StorageHandle>>>,
    /// What this daemon hears of the other devices, to tell which are gone.
    listener: storage::SharedListener,
    runners: runner::Runners,
    /// The records of the sessions that run here, with what each was told.
    records: runner::SessionRecords,
    /// The checks the daemon runs as sessions submit.
    submissions: runner::SubmissionChecks,
    /// Taken while checks run in the check worktree of a workforce, which they share; merges
    /// take it before submissions.
    checking: Arc<runner::CheckTurns>,
    /// Taken while a session starts, from reading the state until `SessionStarted` is written.
    starting: runner::StartLocks,
    /// Taken while a session ends, so that two ends of one session, such as the agent's submit
    /// and a timeout, do not both act; ends of other sessions do not wait.
    ending: Arc<keyed_locks::KeyedLocks<SessionId>>,
    /// Taken while it is decided what a session is told during its turn, by a prompt or by a refused
    /// submission, so that one thing is not told by both.
    telling: Arc<keyed_locks::KeyedLocks<SessionId>>,
    /// Taken while a snapshot of a session's work is taken, as it writes the session's index.
    snapshotting: Arc<keyed_locks::KeyedLocks<SessionId>>,
    /// Taken while a workforce is opened, because its store can be open only once.
    opening: Arc<keyed_locks::KeyedLocks<WorkforceId>>,
    /// Held while a workforce's bare repository is made, so two callers do not both make it.
    repositories: Arc<keyed_locks::KeyedLocks<WorkforceId>>,
    held: Arc<permissions::Held>,
    /// Whom each connection to the socket acts for.
    callers: caller::Callers,
    scrubbers: scrub::Scrubbers,
    judges: judges::Judges,
    probes: sandbox::Probes,
    loaded: Mutex<BTreeMap<WorkforceId, Arc<Loaded>>>,
    /// Stores that failed to open, so each is reported once.
    failed: Mutex<std::collections::BTreeSet<WorkforceId>>,
    /// When the caches of each workforce were last measured against the budget.
    caches_measured: Mutex<BTreeMap<WorkforceId, std::time::Instant>>,
    /// Turns true when the daemon halts; its background tasks then return.
    halted: tokio::sync::watch::Sender<bool>,
    /// What is wrong with this machine, as what failed said.
    faults: faults::Faults,
    notifications: Arc<notify::Notifications>,
    /// What the caches of each workforce took when they were last checked against the budget.
    /// A workforce without a budget has none.
    cache_usage: Mutex<BTreeMap<WorkforceId, caches::CacheUsage>>,
    /// For the tests: the next write of an event this matches fails once.
    failing_write: Mutex<Option<WriteMatcher>>,
    /// For the tests: changes when [`Daemon::backdate_presence`] or [`Daemon::slept`] does, which wakes the
    /// dispatchers, as their tick would have in the time it stands for.
    backdated: tokio::sync::watch::Sender<()>,
    /// For the tests: held by [`Daemon::hold_starts`], while which a start waits once it took its
    /// lock.
    starts_held: tokio::sync::RwLock<()>,
    /// For the tests: runs once, after the next merge found the target at the tip and before it
    /// reads the target to merge onto.
    #[cfg(test)]
    before_merge_tree: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// For the tests: the forge of the origin, in place of `gh`.
    forge: std::sync::OnceLock<Arc<dyn wf_vcs::Forge>>,
    /// How many principal reviews the daemon found to merge into the target when it first checked
    /// them; the tests wait on it to know a check ran.
    reviews_found_merging: std::sync::atomic::AtomicUsize,
    /// The transcripts of sessions on other devices that the principal follows.
    followed: transcript_copy::Followed,
}

impl Daemon {
    pub async fn start(launch: Launch, device: DeviceSigner) -> Result<Arc<Self>, DaemonError> {
        // Before anything the running daemon holds: its installed `wf` and its stores, which a
        // second daemon would wait for in vain.
        if a_daemon_answers(&launch.socket).await {
            return Err(DaemonError::AlreadyRunning(launch.socket.clone()));
        }
        if let Some(binary) = &launch.wf_binary {
            install_wf(binary, &launch.data_dir.bin())?;
        }
        let daemon = Arc::new(Self {
            launch,
            device,
            node: tokio::sync::OnceCell::new(),
            listener: storage::listen_from_now(),
            runners: runner::Runners::default(),
            records: runner::SessionRecords::default(),
            submissions: runner::SubmissionChecks::default(),
            checking: Default::default(),
            starting: runner::StartLocks::default(),
            ending: Default::default(),
            telling: Default::default(),
            snapshotting: Default::default(),
            opening: Default::default(),
            repositories: Default::default(),
            held: Arc::default(),
            callers: caller::Callers::default(),
            scrubbers: scrub::Scrubbers::default(),
            judges: judges::Judges::default(),
            probes: sandbox::Probes::default(),
            loaded: Mutex::new(BTreeMap::new()),
            failed: Mutex::new(Default::default()),
            caches_measured: Mutex::new(BTreeMap::new()),
            halted: tokio::sync::watch::Sender::new(false),
            faults: faults::Faults::default(),
            notifications: Arc::default(),
            cache_usage: Mutex::new(BTreeMap::new()),
            failing_write: Mutex::new(None),
            backdated: tokio::sync::watch::Sender::new(()),
            starts_held: tokio::sync::RwLock::new(()),
            #[cfg(test)]
            before_merge_tree: Mutex::new(None),
            forge: std::sync::OnceLock::new(),
            reviews_found_merging: Default::default(),
            followed: Default::default(),
        });
        // Before a check of its own runs, which carries the same mark.
        processes::stop_what_earlier_daemons_left(
            &daemon.launch.data_dir,
            daemon.launch.data_dir.workforce_ids(),
        )
        .await;
        daemon.load_stored_workforces().await;
        crate::spawn(rescan(Arc::downgrade(&daemon)));
        crate::spawn(keep_listening(Arc::downgrade(&daemon)));
        Ok(daemon)
    }

    /// For the tests: how many principal reviews the daemon has found to merge when first checking
    /// them.
    pub fn reviews_found_merging(&self) -> usize {
        self.reviews_found_merging
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn device(&self) -> wf_core::identity::DeviceKey {
        self.device.key()
    }

    /// Stops the harness of every session and judge without ending the sessions, and the daemon's
    /// background tasks, so that the next daemon resumes the sessions. Waits until the harnesses
    /// and the network endpoint are closed.
    pub async fn halt(&self) {
        self.halted.send_replace(true);
        // A check stops as the daemon halts, and the turn at the checks is handed on once what
        // it started is stopped: none outlives the daemon.
        if tokio::time::timeout(CHECKS_HALT_GRACE, self.checking.until_free())
            .await
            .is_err()
        {
            tracing::warn!("the checks did not stop within {CHECKS_HALT_GRACE:?}");
        }
        self.runners.halt().await;
        self.judges.close().await;
        self.close_endpoint().await;
    }

    async fn close_endpoint(&self) {
        // Starts none, but waits for one that is being started.
        let Ok(node) = self.node.get_or_try_init(|| async { Err(()) }).await else {
            return;
        };
        if tokio::time::timeout(ENDPOINT_CLOSE_GRACE, node.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("the network endpoint did not close within {ENDPOINT_CLOSE_GRACE:?}");
        }
    }

    /// Takes `error` as the error of a write of the daemon that failed: whether it says the disk
    /// is full. For the tests, which cannot fill a disk.
    #[doc(hidden)]
    pub fn write_failed(&self, what: &str, error: &std::io::Error) -> bool {
        self.faults.note_space(what, error)
    }

    /// Has the disks measure as full, or again as they are. For the tests, which cannot fill a disk.
    #[doc(hidden)]
    pub fn measure_disks_as_full(&self, full: bool) {
        self.faults.measure_disks_as_full(full);
    }

    /// Has this daemon start, and hear what it heard, `by` earlier, and look for what to start
    /// again. For the tests, which cannot wait out a lease.
    #[doc(hidden)]
    pub fn backdate_presence(&self, by: std::time::Duration) {
        let by_ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.listener().backdate(by_ms);
        self.backdated.send_replace(());
    }

    /// Has the machine of this daemon have slept for `by` until now, and look for what to start.
    /// For the tests, which cannot have the machine sleep.
    #[doc(hidden)]
    pub fn slept(&self, by: std::time::Duration) {
        let by_ms = u64::try_from(by.as_millis()).unwrap_or(u64::MAX);
        self.listener().slept(by_ms);
        self.backdated.send_replace(());
    }

    /// Has `forge` stand for the forge of the origin, in place of `gh`. For the tests.
    #[doc(hidden)]
    pub fn use_forge(&self, forge: Arc<dyn wf_vcs::Forge>) {
        assert!(self.forge.set(forge).is_ok(), "the forge is set once");
    }

    /// Holds every session start, once it took the lock of its item and role and before it reads
    /// the state, until the guard drops. For the tests, so that other starts come while the first
    /// holds the lock.
    #[doc(hidden)]
    pub async fn hold_starts(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.starts_held.write().await
    }

    /// Has the next write of an event that `matching` accepts fail once, as a write fails on a
    /// full disk. For the tests, which cannot fill a disk.
    #[doc(hidden)]
    pub fn fail_next_write(&self, matching: WriteMatcher) {
        *self.failing_write.lock().unwrap() = Some(matching);
    }

    /// Whether a write of `body` is the one to fail, which is the case only once.
    pub(crate) fn write_fails(&self, body: &EventBody) -> bool {
        let mut failing = self.failing_write.lock().unwrap();
        if failing.is_some_and(|matching| matching(body)) {
            *failing = None;
            return true;
        }
        false
    }

    /// Completes once the daemon halts.
    pub(crate) async fn until_halted(&self) {
        let mut halted = self.halted.subscribe();
        let _ = halted.wait_for(|halted| *halted).await;
    }

    /// The directory with the daemon's copy of `wf`, if it made one.
    pub(crate) fn bin_dir(&self) -> Option<PathBuf> {
        self.launch
            .wf_binary
            .as_ref()
            .map(|_| self.launch.data_dir.bin())
    }

    /// The network node of this machine, started on first use.
    pub async fn node(&self) -> Result<Arc<Node<StorageHandle>>, NetError> {
        self.node
            .get_or_try_init(|| async {
                let node = Node::start(&self.device, self.launch.network.clone()).await?;
                tracing::info!("the network is on");
                Ok(Arc::new(node))
            })
            .await
            .cloned()
    }

    /// Has the node answer the other devices about `id`: sync from its log, and the work and the
    /// transcripts of the sessions of this machine.
    fn serve_on(
        self: &Arc<Self>,
        node: &Node<StorageHandle>,
        id: WorkforceId,
        storage: &StorageHandle,
    ) {
        node.serve(id, storage.clone());
        node.serve_query(query::QueryResponder::new(self));
        node.serve_git(git_service::UploadPack::new(self));
    }

    async fn load_stored_workforces(self: &Arc<Self>) {
        for id in self.launch.data_dir.workforce_ids() {
            if !self.launch.data_dir.store(&id).is_file() {
                continue;
            }
            if self.loaded_workforce(&id).is_some() {
                continue;
            }
            if let Err(error) = self.workforce(id).await {
                let first_time = self
                    .failed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(id);
                if first_time {
                    tracing::warn!("not serving workforce {id}: {}", explain(&error));
                }
            }
        }
    }

    /// The loaded workforce, opened from this machine's data directory on first use.
    pub(crate) async fn workforce(
        self: &Arc<Self>,
        id: WorkforceId,
    ) -> Result<Arc<Loaded>, DaemonError> {
        if let Some(existing) = self.loaded_workforce(&id) {
            return Ok(existing);
        }
        // The open runs as a task of its own, so a caller that gives up halfway cannot leave a
        // finished open behind that nobody inserts, with the lock released.
        let daemon = Arc::clone(self);
        crate::spawn(async move { daemon.open_workforce(id).await })
            .await
            .map_err(|error| DaemonError::Io {
                path: self.launch.data_dir.store(&id),
                source: std::io::Error::other(error),
            })?
    }

    async fn open_workforce(self: &Arc<Self>, id: WorkforceId) -> Result<Arc<Loaded>, DaemonError> {
        // Opening folds the whole log, so it runs outside the `loaded` lock, which every lookup
        // takes. A store can be open only once, so opens of one workforce wait for each other.
        let _opening = self.opening.lock(id).await;
        if let Some(existing) = self.loaded_workforce(&id) {
            return Ok(existing);
        }
        let path = self.launch.data_dir.store(&id);
        if !path.is_file() {
            return Err(DaemonError::UnknownWorkforce(id));
        }
        // Every write to the log goes through the storage task, so it is where a full disk is
        // noticed, whoever wrote: a session, the principal, an agent, the merge task or a peer.
        let history = {
            let daemon = Arc::downgrade(self);
            move || Some(Box::new(ParentHistory(daemon.clone())) as Box<dyn HistorySource>)
        };
        let note_space = {
            let daemon = Arc::downgrade(self);
            move |error: &(dyn std::error::Error + 'static)| {
                if let Some(daemon) = daemon.upgrade() {
                    daemon.faults.note_space("the event log", error);
                }
            }
        };
        let listener = Arc::clone(&self.listener);
        let storage = tokio::task::spawn_blocking(move || {
            StorageHandle::open(path, id, listener, history, note_space)
        })
        .await
        .map_err(|error| DaemonError::Io {
            path: self.launch.data_dir.store(&id),
            source: std::io::Error::other(error),
        })??;
        // With the network on, serve at once: a device may sync a fork right after it was made.
        if let Some(node) = self.node.get() {
            self.serve_on(node, id, &storage);
        }
        let catch_up = peers::CatchUp::new(self.listening_breaks());
        let removal_notice = RemovalNotice::at(self.launch.data_dir.removal_notice(&id));
        crate::spawn(go_online_when_needed(
            Arc::downgrade(self),
            id,
            storage.clone(),
            catch_up.clone(),
            removal_notice.clone(),
        ));
        self.ensure_bare_repository(id, &storage).await;
        let entry = Arc::new(Loaded {
            storage,
            catch_up,
            removal_notice,
            merges: runner::MergeQueue::default(),
            pull_requests: runner::PullRequests::default(),
            commits: commits::Commits::default(),
            task_refs: tokio::sync::Mutex::new(()),
            targets: runner::TargetBranches::default(),
            ask_forge: tokio::sync::Notify::new(),
            bare: std::sync::OnceLock::new(),
            unresumed: Default::default(),
        });
        self.loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id, Arc::clone(&entry));
        crate::spawn(runner::run_merger(
            Arc::downgrade(self),
            id,
            Arc::clone(&entry),
        ));
        crate::spawn(runner::run_targets(
            Arc::downgrade(self),
            id,
            Arc::clone(&entry),
        ));
        crate::spawn(runner::run_origin(
            Arc::downgrade(self),
            id,
            Arc::clone(&entry),
        ));
        crate::spawn(runner::run_pull_requests(
            Arc::downgrade(self),
            id,
            Arc::clone(&entry),
        ));
        crate::spawn(commits::run_commits(
            Arc::downgrade(self),
            id,
            Arc::clone(&entry),
            commits::DeviceFetcher::new(self, id),
        ));
        let daemon = Arc::downgrade(self);
        let started = Arc::clone(&entry);
        crate::spawn(async move {
            let Some(daemon) = caught_up(&daemon, &started).await else {
                return;
            };
            daemon.resume_sessions(id, &started).await;
            // Before their repositories are tidied.
            daemon.name_heads_left_behind(id, &started).await;
            daemon.stop_what_ended_sessions_left(id, &started).await;
            daemon.remove_stray_repositories(id, &started).await;
            daemon.keep_caches_in_budget(id, &started).await;
            // Last and on its own: on a first start it reads every transcript of the device,
            // and nothing waits for it.
            let counting = Arc::clone(&daemon);
            let counted = Arc::clone(&started);
            crate::spawn(async move { counting.count_ended_sessions(id, &counted).await });
            let weak = Arc::downgrade(&daemon);
            drop(daemon);
            runner::run_dispatcher(weak, id, started).await;
        });
        Ok(entry)
    }

    /// Makes the bare repository of a workforce that has none yet: from the repository an earlier
    /// version remembered (its target and item branches, which also gets the remote `wf`), or
    /// empty when the workforce never had one or its checkout is gone. It waits for the policy,
    /// which a joined or forked workforce gets by sync after it loads, so it is called again
    /// wherever the repository is first needed. A failure is only logged, and tried again.
    pub(crate) async fn ensure_bare_repository(&self, id: WorkforceId, storage: &StorageHandle) {
        let _making = self.repositories.lock(id).await;
        let directory = self.launch.data_dir.workforce(&id);
        let bare = wf_vcs::bare_repository(&directory);
        if bare.join("HEAD").is_file() {
            return;
        }
        let merge = storage
            .with(|replica| {
                replica
                    .state()
                    .policy()
                    .map(|config| config.policy.merge.clone())
            })
            .await;
        let Ok(Some(merge)) = merge else {
            return;
        };
        let (target, upstream) = (merge.target, wf_vcs::Upstream::from(&merge.mode));
        let remembered = directory.join(LEGACY_REPOSITORY_FILE);
        let checkout = std::fs::read_to_string(&remembered)
            .ok()
            .map(|text| PathBuf::from(text.trim()))
            .filter(|path| !path.as_os_str().is_empty());
        let made = tokio::task::spawn_blocking(move || {
            wf_vcs::GitCli::create_bare_repository(
                &bare,
                target.as_str(),
                checkout.as_deref(),
                upstream,
            )
            .map(|_| ())
        })
        .await;
        match made {
            Ok(Ok(())) => {
                let _ = std::fs::remove_file(&remembered);
            }
            Ok(Err(error)) => tracing::warn!(
                "could not make the repository of workforce {id}: {}",
                crate::explain(&error)
            ),
            Err(error) => tracing::warn!(
                "could not make the repository of workforce {id}: {}",
                crate::explain(&error)
            ),
        }
    }

    /// The loaded workforce, if it is one and its storage is running: nothing is opened.
    pub(crate) fn loaded_workforce(&self, id: &WorkforceId) -> Option<Arc<Loaded>> {
        self.loaded
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .filter(|loaded| !loaded.storage.is_closed())
            .cloned()
    }

    /// Like [`Daemon::workforce`], and creates the workforce empty when this machine does not
    /// have it yet, so it can be taken in from other devices.
    pub(crate) async fn follow(
        self: &Arc<Self>,
        id: WorkforceId,
    ) -> Result<Arc<Loaded>, DaemonError> {
        let directory = self.launch.data_dir.workforce(&id);
        let store = self.launch.data_dir.store(&id);
        // A task of its own, like the open in `workforce`, so it finishes whatever the caller does.
        let daemon = Arc::clone(self);
        crate::spawn(async move {
            // Redb allows one open, so the pre-create waits for a concurrent `workforce` open.
            let _opening = daemon.opening.lock(id).await;
            if daemon.loaded_workforce(&id).is_none() {
                tokio::task::spawn_blocking(move || {
                    std::fs::create_dir_all(&directory).map_err(|source| DaemonError::Io {
                        path: directory.clone(),
                        source,
                    })?;
                    drop(RedbStore::open(&store).map_err(OpenError::at(&store))?);
                    Ok::<_, DaemonError>(())
                })
                .await
                .map_err(|error| DaemonError::Io {
                    path: daemon.launch.data_dir.store(&id),
                    source: std::io::Error::other(error),
                })??;
            }
            Ok::<_, DaemonError>(())
        })
        .await
        .map_err(|error| DaemonError::Io {
            path: self.launch.data_dir.store(&id),
            source: std::io::Error::other(error),
        })??;
        self.workforce(id).await
    }

    /// Founds the fork that `genesis` starts from `parent`, which is a workforce of this daemon,
    /// and starts serving it. The history is taken from the parent, so the fork is complete as
    /// soon as it exists. If it cannot be founded nothing is left behind.
    pub(crate) async fn create_fork(
        self: &Arc<Self>,
        parent: &Loaded,
        genesis: Event,
    ) -> Result<(), DaemonError> {
        let child = WorkforceId::from(genesis.id());
        let directory = self.launch.data_dir.workforce(&child);
        std::fs::create_dir_all(&directory).map_err(|source| DaemonError::Io {
            path: directory.clone(),
            source,
        })?;
        let path = self.launch.data_dir.store(&child);
        let created = {
            let path = path.clone();
            let device = self.device.clone();
            parent
                .storage
                .with(move |replica| {
                    let store = RedbStore::open(path)?;
                    Replica::create_fork(store, genesis, replica, &device, wf_store::now_ms())
                        .map(drop)
                })
                .await?
        };
        if let Err(error) = created {
            let _ = std::fs::remove_file(&path);
            return Err(error.into());
        }
        self.workforce(child).await?;
        Ok(())
    }

    /// Founds the workforce of `founding` as this daemon's device and starts serving it at once,
    /// so it does not wait for the next rescan to find it.
    pub(crate) async fn found(
        self: &Arc<Self>,
        founding: founding::Founding,
    ) -> Result<WorkforceId, DaemonError> {
        let founding = founding
            .sign(&self.device, wf_store::now_ms())
            .map_err(founding::FoundingError::from)?;
        let id = founding.workforce();
        // A task of its own, like the open in `workforce`, so it finishes whatever the caller does.
        let daemon = Arc::clone(self);
        crate::spawn(async move {
            // Held while the store is written, so a rescan that finds it waits to open it.
            let _opening = daemon.opening.lock(id).await;
            let data_dir = daemon.launch.data_dir.clone();
            let device = daemon.device.clone();
            tokio::task::spawn_blocking(move || founding.create(&data_dir, &device))
                .await
                .map_err(|error| DaemonError::Io {
                    path: daemon.launch.data_dir.workforce(&id),
                    source: std::io::Error::other(error),
                })??;
            Ok::<_, DaemonError>(())
        })
        .await
        .map_err(|error| DaemonError::Io {
            path: self.launch.data_dir.workforce(&id),
            source: std::io::Error::other(error),
        })??;
        self.workforce(id).await?;
        Ok(id)
    }

    /// Joins the workforce of `code` with this daemon's device key, through the first of the
    /// devices it names that can be reached. A refusal ends it at once.
    pub(crate) async fn join(
        self: &Arc<Self>,
        loaded: &Loaded,
        code: &InviteCode,
        profile: DeviceProfile,
        accepted: Signed<MemberAccepted>,
    ) -> Result<(), DaemonError> {
        let mut failures = Vec::new();
        for bootstrap in &code.bootstrap {
            let storage = loaded.storage.clone();
            let signer = self.device.clone();
            let (invite, profile, accepted) = (code.invite, profile.clone(), accepted.clone());
            let proof = code
                .prove(signer.key())
                .map_err(|error| NetError::JoinAuthoring(error.into()))?;
            let author = {
                let storage = storage.clone();
                move || async move {
                    storage
                        .with(move |replica| {
                            replica.bind_device(
                                &signer,
                                invite,
                                proof,
                                accepted,
                                profile,
                                wf_store::now_ms(),
                            )
                        })
                        .await?
                        .map_err(Into::into)
                }
            };
            let node = self.node().await?;
            let joined = match wf_net::endpoint_id(*bootstrap) {
                Ok(peer) => node.join(code, peer, &storage, author).await,
                Err(error) => Err(error),
            };
            match joined {
                Ok(()) => {
                    self.build_repository_from(code.workforce, *bootstrap, &storage)
                        .await;
                    return Ok(());
                }
                Err(error @ (NetError::JoinRefused { .. } | NetError::JoinAuthoring(_))) => {
                    return Err(error.into());
                }
                Err(error) => failures.push(crate::explain(&error)),
            }
        }
        Err(DaemonError::JoinFailed(failures.join("; ")))
    }

    /// Serves the CLI on the socket until `shutdown` completes.
    pub async fn serve(
        self: Arc<Self>,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), DaemonError> {
        let listener = self.bind_socket().await?;
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        // Out of file descriptors, say: retrying at once would spin.
                        tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                        continue;
                    };
                    crate::spawn(server::handle(Arc::clone(&self), stream));
                }
            }
        }
        let _ = std::fs::remove_file(&self.launch.socket);
        Ok(())
    }

    async fn bind_socket(&self) -> Result<UnixListener, DaemonError> {
        use std::os::unix::fs::PermissionsExt;

        let socket_error = |source| DaemonError::Socket {
            path: self.launch.socket.clone(),
            source,
        };
        if let Some(parent) = self.launch.socket.parent() {
            data_dir::create_private_directory(parent).map_err(socket_error)?;
        }
        if self.launch.socket.exists() {
            if a_daemon_answers(&self.launch.socket).await {
                return Err(DaemonError::AlreadyRunning(self.launch.socket.clone()));
            }
            let _ = std::fs::remove_file(&self.launch.socket);
        }
        // After a running daemon would have answered, so its token stays; before the socket
        // takes connections, so a client finds this daemon's token.
        self.callers
            .publish(&self.launch.data_dir)
            .map_err(|source| DaemonError::Io {
                path: self.launch.data_dir.principal_token(),
                source,
            })?;
        // Of sessions an earlier daemon ran.
        domains::remove_sockets(&self.launch.socket);
        let listener = UnixListener::bind(&self.launch.socket).map_err(socket_error)?;
        std::fs::set_permissions(&self.launch.socket, std::fs::Permissions::from_mode(0o600))
            .map_err(socket_error)?;
        Ok(listener)
    }

    fn listener(&self) -> std::sync::MutexGuard<'_, Listener> {
        storage::lock(&self.listener)
    }

    /// What this daemon knows now of which other devices are there, and the time it knows it at,
    /// in milliseconds since the epoch. Judge who is gone by that time: a clock read later may be
    /// one read after a sleep.
    pub(crate) fn presence_now(&self) -> (Presence, u64) {
        let mut listener = self.listener();
        let now_ms = wf_store::now_ms();
        (listener.presence(now_ms), now_ms)
    }

    /// How often the listening of this daemon broke off so far, as over a sleep of its machine.
    pub(crate) fn listening_breaks(&self) -> u64 {
        self.listener().breaks(wf_store::now_ms())
    }

    pub(crate) fn signer(&self) -> &DeviceSigner {
        &self.device
    }
}

/// Whether a daemon serves on `socket`: a socket file that nothing answers on is one left behind.
async fn a_daemon_answers(socket: &Path) -> bool {
    tokio::net::UnixStream::connect(socket).await.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installed_wf_stays_when_the_original_changes() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("wf");
        let bin = DataDir::new(root.path().join("data")).bin();
        std::fs::write(&original, "first build").unwrap();
        install_wf(&original, &bin).unwrap();
        std::fs::write(&original, "second build").unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.join("wf")).unwrap(),
            "first build"
        );

        install_wf(&original, &bin).unwrap();
        assert_eq!(
            std::fs::read_to_string(bin.join("wf")).unwrap(),
            "second build"
        );
    }

    use wf_core::testing::Fixture;
    use wf_store::{RedbStore, Replica};

    #[tokio::test]
    async fn a_workforce_whose_policy_arrives_after_it_loads_gets_its_bare_repository_then() {
        let directory = tempfile::TempDir::new().unwrap();
        let fixture = Fixture::new(1);
        let id = fixture.workforce();
        let data_dir = DataDir::new(directory.path().to_path_buf());
        // A joined workforce: its store is there, its log not yet synced.
        std::fs::create_dir_all(data_dir.workforce(&id)).unwrap();
        drop(Replica::open(RedbStore::open(data_dir.store(&id)).unwrap(), id).unwrap());
        let daemon = Daemon::start(
            Launch {
                data_dir: data_dir.clone(),
                socket: directory.path().join("daemon.sock"),
                network: wf_net::Network::Direct,
                harnesses: Default::default(),
                machine_config: None,
                wf_binary: None,
                machine: wf_nono::Machine::below(directory.path(), Default::default()),
                intervals: Intervals::default(),
            },
            fixture.devices[0].clone(),
        )
        .await
        .unwrap();
        let loaded = daemon.open_workforce(id).await.unwrap();
        let bare = wf_vcs::bare_repository(&data_dir.workforce(&id));
        assert!(!bare.join("HEAD").exists(), "no policy to name the target");

        let genesis = fixture.genesis.clone();
        loaded
            .storage
            .with(move |replica| replica.receive(genesis))
            .await
            .unwrap()
            .unwrap();
        for _ in 0..250 {
            if bare.join("HEAD").is_file() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the repository was not made when the policy arrived");
    }
}
