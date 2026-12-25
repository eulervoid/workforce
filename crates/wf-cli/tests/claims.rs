//! Claims between the daemons of two devices of one principal: two that claim one item before
//! they sync end one session `Outclaimed`, and a device that went silent has its session taken
//! over after the lease, which it stops once it hears of it, naming its last head. Placement: of
//! two devices that could start an agent on an item, the first by rank starts and the other waits
//! its turn, once it has heard from the first, and takes over when the first is gone.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tracing::instrument::WithSubscriber;
use wf_core::event::{AgentDefined, Event, EventBody};
use wf_core::id::{HashId, SessionId, TaskId, WorkforceId};
use wf_core::identity::{Actor, DeviceKey};
use wf_core::item::TaskState;
use wf_core::name::{AgentName, HarnessName};
use wf_core::session::{CommitId, EndReason, SessionRole};
use wf_core::state::{State, Trust};
use wf_core::testing::*;
use wf_daemon::client::DaemonClient;
use wf_daemon::data_dir::STORE_FILE;
use wf_daemon::{Daemon, DataDir, Launch};
use wf_harness::AcpAgentConfig;
use wf_net::Network;
use wf_store::{RedbStore, Replica};
use wf_vcs::GitCli;
use wf_vcs::testing::TestRepository;

mod common;

use common::{DaemonLog, LOG_TAIL, bare_repository_with_main, fake_agent, on_runtime, serving};

/// Commits once, with a file left uncommitted, then works until it is stopped.
const SCRIPT: &str = "\
sh echo draft > draft.txt && echo work > work.txt && git add work.txt && git -c user.email=coder@example.com commit -q -m work
hang
";

/// The agent `coder` on the fake harness, and a task for it.
fn workforce_with_a_task(fixture: &Fixture) -> (Vec<Event>, TaskId) {
    let mut state = fixture.state();
    let coder = EventBody::AgentDefined(AgentDefined {
        name: AgentName::new("coder").unwrap(),
        harness: HarnessName::new("fake").unwrap(),
        model: None,
        instructions: None,
        capabilities: vec![],
        roles: Default::default(),
        autonomy: Default::default(),
    });
    let defined = fixture.apply(&mut state, 0, 2_000, coder);
    let created = fixture.apply(&mut state, 0, 2_001, create("claimed twice"));
    let item = created.id().into();
    (vec![defined, created], item)
}

/// The agent `coder`, started by the dispatcher, hosted by both devices, and a task for it; with
/// the two devices in the order they rank for the task.
fn workforce_with_an_auto_agent(fixture: &Fixture) -> (Vec<Event>, TaskId, [usize; 2]) {
    let mut state = fixture.state();
    let coder = EventBody::AgentDefined(AgentDefined {
        name: AgentName::new("coder").unwrap(),
        harness: HarnessName::new("fake").unwrap(),
        model: None,
        instructions: None,
        capabilities: vec![],
        roles: Default::default(),
        autonomy: wf_core::autonomy::Autonomy {
            start: wf_core::autonomy::StartMode::Auto,
            ..Default::default()
        },
    });
    let mut events = vec![fixture.apply(&mut state, 0, 2_000, coder)];
    for device in 0..2 {
        let profile = EventBody::DeviceProfile(wf_core::event::DeviceProfile {
            name: format!("device {device}"),
            hardware: "test".into(),
            agents: BTreeMap::from([(AgentName::new("coder").unwrap(), 1)]),
            max_sessions: 1,
        });
        events.push(fixture.apply(&mut state, device, 2_001, profile));
    }
    let created = fixture.apply(&mut state, 0, 2_002, create("placed"));
    let item = created.id().into();
    events.push(created);
    let presence = wf_core::claims::Presence::new(2_002, []);
    let placement = state.placement(fixture.devices[0].key(), &presence, 2_002);
    let ranked = placement.ranked(item, &SessionRole::Work);
    let index = |key| {
        (0..2)
            .find(|device| fixture.devices[*device].key() == key)
            .unwrap()
    };
    assert_eq!(ranked.len(), 2, "both devices could take the task");
    (events, item, [index(ranked[0]), index(ranked[1])])
}

/// The work sessions on `item`, with the device of each.
fn work_sessions(state: &State, item: TaskId) -> Vec<(SessionId, DeviceKey)> {
    state
        .sessions_of(item)
        .filter(|session| session.role() == SessionRole::Work)
        .map(|session| (session.id(), session.device()))
        .collect()
}

struct Device {
    directory: Arc<TempDir>,
    daemon: Arc<Daemon>,
    serving: tokio::task::JoinHandle<()>,
    socket: PathBuf,
    key: DeviceKey,
    log: DaemonLog,
}

/// A test that fails, by a wait that timed out or an assertion, tells what each daemon was doing.
impl Drop for Device {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "the end of the daemon log of device {}:\n{}",
                self.key,
                self.log.tail(LOG_TAIL)
            );
        }
    }
}

impl Device {
    /// A daemon for `device` whose store already has the genesis and `events`, and whose bare
    /// repository has the `main` of `repository`.
    async fn start(
        fixture: &Fixture,
        device: usize,
        events: &[Event],
        repository: &Arc<TestRepository>,
    ) -> Self {
        // The devices of most tests find each other only later, or never.
        Self::start_catching_up(fixture, device, events, repository, Duration::ZERO).await
    }

    /// Like [`Device::start`], with a daemon that waits for `catch_up` at most to hear from the
    /// other device.
    async fn start_catching_up(
        fixture: &Fixture,
        device: usize,
        events: &[Event],
        repository: &Arc<TestRepository>,
        catch_up: Duration,
    ) -> Self {
        let directory = TempDir::new().unwrap();
        let data_dir = DataDir::new(directory.path().to_path_buf());
        // Off the runtime's threads, as it runs git, so that the caller's limit covers it.
        blocking({
            let (data_dir, workforce) = (data_dir.clone(), fixture.workforce());
            let (genesis, events) = (fixture.genesis.clone(), events.to_vec());
            let repository = Arc::clone(repository);
            move || {
                let store_directory = data_dir.workforce(&workforce);
                std::fs::create_dir_all(&store_directory).unwrap();
                let store = RedbStore::open(store_directory.join(STORE_FILE)).unwrap();
                let mut replica = Replica::open(store, workforce).unwrap();
                replica.receive(genesis).unwrap();
                for event in events {
                    replica.receive(event).unwrap();
                }
                drop(replica);
                bare_repository_with_main(&data_dir, workforce, &repository);
            }
        })
        .await;
        Self::launch(fixture, device, Arc::new(directory), catch_up).await
    }

    /// Stops the daemon as `wf daemon stop` does, and waits until it has let go of the store.
    async fn stop(self) -> Arc<TempDir> {
        within("halting the daemon", self.daemon.halt()).await;
        self.serving.abort();
        let directory = Arc::clone(&self.directory);
        drop(self);
        directory
    }

    /// Starts a daemon for `device` on what is in `directory`.
    async fn launch(
        fixture: &Fixture,
        device: usize,
        directory: Arc<TempDir>,
        catch_up: Duration,
    ) -> Self {
        let data_dir = DataDir::new(directory.path().to_path_buf());
        let script = directory.path().join("script");
        std::fs::write(&script, SCRIPT).unwrap();
        let machine_config = directory.path().join("config.toml");
        std::fs::write(&machine_config, "[sandbox]\nkind = \"off\"\n").unwrap();
        let harnesses = BTreeMap::from([(
            HarnessName::new("fake").unwrap(),
            AcpAgentConfig::new(fake_agent()).env("FAKE_AGENT_SCRIPT", script.to_string_lossy()),
        )]);
        let socket = directory.path().join("daemon.sock");
        let log = DaemonLog::default();
        let dispatch = log.dispatch();
        let daemon = Daemon::start(
            Launch {
                data_dir,
                socket: socket.clone(),
                network: Network::Direct,
                harnesses,
                machine_config: Some(machine_config),
                // The bridge `git fetch` runs.
                wf_binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_wf"))),
                intervals: wf_daemon::Intervals {
                    catch_up,
                    ..Default::default()
                },
            },
            fixture.devices[device].clone(),
        )
        .with_subscriber(dispatch.clone())
        .await
        .unwrap();
        let serving_task = tokio::spawn({
            let daemon = Arc::clone(&daemon);
            async move { daemon.serve(std::future::pending()).await.unwrap() }
                .with_subscriber(dispatch)
        });
        serving(&socket).await;
        Self {
            directory,
            daemon,
            serving: serving_task,
            socket,
            key: fixture.devices[device].key(),
            log,
        }
    }

    /// A client of this device's daemon. Connecting blocks until the daemon answers the
    /// handshake, so it runs off the runtime's threads, which serve the daemon.
    async fn client(&self) -> DaemonClient {
        let token = DataDir::new(self.directory.path().to_path_buf()).read_principal_token();
        let socket = self.socket.clone();
        within(
            "connecting to the daemon",
            blocking(move || {
                DaemonClient::connect(&socket, token)
                    .unwrap()
                    .expect("a daemon")
            }),
        )
        .await
    }

    async fn state(&self, workforce: WorkforceId) -> State {
        let mut client = self.client().await;
        within(
            "reading the state",
            blocking(move || client.state(workforce).unwrap()),
        )
        .await
    }

    /// Starts a session of `coder` on `item` as `wf session start` does.
    async fn start_session(
        &self,
        workforce: WorkforceId,
        item: TaskId,
    ) -> Result<SessionId, String> {
        let mut client = self.client().await;
        within(
            "starting a session",
            blocking(move || {
                client
                    .start_session(workforce, AgentName::new("coder").unwrap(), item, None)
                    .map_err(|error| wf_core::error_chain(&error))
            }),
        )
        .await
    }

    async fn sync_now(&self, workforce: WorkforceId) {
        let mut client = self.client().await;
        within(
            "syncing",
            blocking(move || client.sync_now(workforce).unwrap()),
        )
        .await;
    }

    /// Waits until the state of this device's daemon passes `check`, for up to a minute.
    async fn wait_for(&self, workforce: WorkforceId, what: &str, check: impl Fn(&State) -> bool) {
        within(what, async {
            while !check(&self.state(workforce).await) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }

    /// Waits until the agent working on `item` here has made its commit.
    async fn committed(&self, workforce: WorkforceId, item: TaskId) {
        let repository = wf_vcs::task_repository(
            &DataDir::new(self.directory.path().to_path_buf()).workforce(&workforce),
            item,
        );
        eventually("the agent commits", async || {
            let repository = repository.clone();
            blocking(move || {
                std::process::Command::new("git")
                    .args(["log", "-1", "--format=%s"])
                    .current_dir(repository)
                    .output()
                    .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "work")
            })
            .await
        })
        .await;
    }

    /// Whether the transcript of `session` here has a snapshot recorded at `point` that brought in
    /// the file the agent did not commit.
    fn has_snapshot(&self, workforce: WorkforceId, session: SessionId, point: &str) -> bool {
        let transcript =
            DataDir::new(self.directory.path().to_path_buf()).transcript(&workforce, session);
        std::fs::read_to_string(transcript)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .map(|entry| entry["message"].clone())
            .filter(|message| message["snapshot"].is_string() && message["at"] == point)
            .any(|message| message["changes"].to_string().contains("draft.txt"))
    }

    fn bare(&self, workforce: WorkforceId) -> PathBuf {
        wf_vcs::bare_repository(
            &DataDir::new(self.directory.path().to_path_buf()).workforce(&workforce),
        )
    }
}

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(job).await.unwrap()
}

/// Awaits `future` for up to a minute, so that a hang fails the test with `what` instead of
/// running forever.
async fn within<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .unwrap_or_else(|_| panic!("{what} did not finish within a minute"))
}

/// Waits until `check` holds, for up to 30 seconds. A check that may block does so in [`blocking`],
/// or the limit does not reach it.
async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    let holds = async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), holds)
        .await
        .unwrap_or_else(|_| panic!("{what} did not happen within 30 seconds"));
}

/// The store in `directory`, once the daemon that was stopped there has let go of it.
async fn opened_once_let_go(directory: &TempDir, workforce: WorkforceId) -> RedbStore {
    let store = DataDir::new(directory.path().to_path_buf()).store(&workforce);
    within("the stopped daemon lets go of the store", async {
        loop {
            let path = store.clone();
            match blocking(move || RedbStore::open(path)).await {
                Ok(store) => break store,
                Err(wf_store::StoreError::Locked) => {}
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
}

async fn test_repository() -> Arc<TestRepository> {
    within(
        "making the repository",
        blocking(|| Arc::new(TestRepository::new())),
    )
    .await
}

/// Lets the nodes of the two devices find each other.
async fn connect(one: &Device, other: &Device) {
    let one_node = within("a node", one.daemon.node()).await.unwrap();
    let other_node = within("a node", other.daemon.node()).await.unwrap();
    one_node.remember(other_node.local_addr());
    other_node.remember(one_node.local_addr());
}

fn reason(state: &State, session: SessionId) -> Option<EndReason> {
    state
        .session(session)
        .and_then(|folded| folded.ended())
        .map(|ended| ended.reason)
}

fn has_commit(bare: &std::path::Path, commit: CommitId) -> bool {
    GitCli::open(bare)
        .and_then(|git| git.has_commit(commit))
        .unwrap_or(false)
}

#[test]
fn a_machine_that_wakes_takes_over_a_session_only_after_it_listened_for_a_lease() {
    on_runtime(async {
        // One daemon, so it runs in a sandbox too: the vm's session is in the log, and the vm is never
        // heard from.
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (mut events, item) = workforce_with_a_task(&fixture);
        let mut state = fixture.state();
        for event in &events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let started = fixture.apply(&mut state, 1, 3_000, start_session("coder", item));
        let on_vm = SessionId::from(started.id());
        let active = fixture.apply(&mut state, 1, 3_001, moved(item, TaskState::Active));
        events.extend([started, active]);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        let lease = laptop.state(workforce).await.lease();

        laptop.daemon.slept(lease + Duration::from_secs(60));
        laptop
            .start_session(workforce, item)
            .await
            .expect_err("the session of the vm holds the item");
        let state = laptop.state(workforce).await;
        assert!(state.session(on_vm).unwrap().is_live());

        laptop
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        let on_laptop = laptop.start_session(workforce, item).await.unwrap();
        let state = laptop.state(workforce).await;
        assert_eq!(reason(&state, on_vm), Some(EndReason::LeaseExpired));
        assert!(state.session(on_laptop).unwrap().is_live());
        within("halting the laptop", laptop.daemon.halt()).await;
    });
}

#[test]
fn a_takeover_whose_start_fails_leaves_the_item_open_for_the_next_start() {
    on_runtime(async {
        // One daemon, so it runs in a sandbox too: the vm's session is in the log, and the vm is never
        // heard from.
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (mut events, item) = workforce_with_a_task(&fixture);
        let mut state = fixture.state();
        for event in &events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let started = fixture.apply(&mut state, 1, 3_000, start_session("coder", item));
        let on_vm = SessionId::from(started.id());
        let active = fixture.apply(&mut state, 1, 3_001, moved(item, TaskState::Active));
        events.extend([started, active]);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        let lease = laptop.state(workforce).await.lease();
        laptop
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));

        laptop
            .daemon
            .fail_next_write(|body| matches!(body, EventBody::SessionStarted(_)));
        laptop
            .start_session(workforce, item)
            .await
            .expect_err("the write of the start fails");
        let state = laptop.state(workforce).await;
        assert_eq!(reason(&state, on_vm), Some(EndReason::LeaseExpired));
        assert_eq!(state.live_state(item), Some(TaskState::Open));

        let on_laptop = laptop.start_session(workforce, item).await.unwrap();
        let state = laptop.state(workforce).await;
        assert!(state.session(on_laptop).unwrap().is_live());
        assert_eq!(state.live_state(item), Some(TaskState::Active));
        within("halting the laptop", laptop.daemon.halt()).await;
    });
}

#[test]
fn two_devices_that_claim_one_item_before_they_sync_end_the_later_session_outclaimed() {
    on_runtime(async {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, item) = workforce_with_a_task(&fixture);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        let vm = within(
            "starting the vm",
            Device::start(&fixture, 1, &events, &repository),
        )
        .await;

        // Neither can reach the other yet, so each claims the item.
        let on_laptop = laptop.start_session(workforce, item).await.unwrap();
        let on_vm = vm.start_session(workforce, item).await.unwrap();
        laptop.committed(workforce, item).await;
        vm.committed(workforce, item).await;
        connect(&laptop, &vm).await;
        laptop.sync_now(workforce).await;

        let state = laptop.state(workforce).await;
        let earlier =
            state.session(on_laptop).unwrap().started() < state.session(on_vm).unwrap().started();
        let (holder, loser, losing_device) = if earlier {
            (on_laptop, on_vm, &vm)
        } else {
            (on_vm, on_laptop, &laptop)
        };
        for device in [&laptop, &vm] {
            device
                .wait_for(workforce, "the later session ends Outclaimed", |state| {
                    reason(state, loser) == Some(EndReason::Outclaimed)
                })
                .await;
        }
        let state = losing_device.state(workforce).await;
        assert!(state.session(holder).unwrap().is_live());
        assert!(
            state.session(loser).unwrap().head().is_some(),
            "the lost session keeps its commit, named at its end"
        );
        assert!(
            losing_device.has_snapshot(workforce, loser, "turn_end"),
            "what it did not commit is in a snapshot"
        );
        within("halting the laptop", laptop.daemon.halt()).await;
        within("halting the vm", vm.daemon.halt()).await;
    });
}

#[test]
fn a_silent_device_is_taken_over_after_the_lease_and_stops_its_session_when_it_hears() {
    on_runtime(async {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, item) = workforce_with_a_task(&fixture);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        let vm = within(
            "starting the vm",
            Device::start(&fixture, 1, &events, &repository),
        )
        .await;
        connect(&laptop, &vm).await;

        let on_vm = vm.start_session(workforce, item).await.unwrap();
        vm.committed(workforce, item).await;
        laptop
            .wait_for(workforce, "the vm's session arrives", |state| {
                state.session(on_vm).is_some()
            })
            .await;
        let refused = laptop
            .start_session(workforce, item)
            .await
            .expect_err("the vm is there, so its claim holds");
        assert!(
            refused.contains("already has a live work session"),
            "{refused}"
        );

        // The vm has not been heard from for longer than the lease, as far as the laptop knows. The
        // vm still syncs, so what it hears ends the silence at once; a start that it beats to it is
        // tried again.
        let lease = laptop.state(workforce).await.lease();
        let mut taken_over = None;
        for _ in 0..20 {
            laptop
                .daemon
                .backdate_presence(lease + Duration::from_secs(60));
            match laptop.start_session(workforce, item).await {
                Ok(session) => {
                    taken_over = Some(session);
                    break;
                }
                Err(error) => assert!(error.contains("already has a live work session"), "{error}"),
            }
        }
        let on_laptop = taken_over.expect("the laptop takes the vm's session over");
        let state = laptop.state(workforce).await;
        assert_eq!(reason(&state, on_vm), Some(EndReason::LeaseExpired));
        assert!(state.session(on_laptop).unwrap().is_live());
        let note = state
            .task(item)
            .and_then(|entry| match entry {
                wf_core::item::TaskEntry::Live(live) => Some(live.item().comments().len()),
                wf_core::item::TaskEntry::Archived(_) => None,
            })
            .unwrap();
        assert!(note > 0, "the takeover says why");

        // The vm hears of it, stops its session and names the commit its agent made, which then
        // reaches the laptop.
        laptop
            .wait_for(
                workforce,
                "the vm names the last head of its session",
                |state| {
                    state
                        .session(on_vm)
                        .is_some_and(|folded| folded.head().is_some())
                },
            )
            .await;
        let head = laptop
            .state(workforce)
            .await
            .session(on_vm)
            .unwrap()
            .head()
            .unwrap();
        let laptop_bare = laptop.bare(workforce);
        eventually("the head arrives on the laptop", async || {
            let laptop_bare = laptop_bare.clone();
            blocking(move || has_commit(&laptop_bare, head)).await
        })
        .await;
        eventually(
            "the vm takes a snapshot of what was not committed",
            async || vm.has_snapshot(workforce, on_vm, "comment"),
        )
        .await;
        let vm_state = vm.state(workforce).await;
        assert_eq!(reason(&vm_state, on_vm), Some(EndReason::LeaseExpired));
        assert!(
            vm_state.session(on_laptop).unwrap().is_live(),
            "the vm does not end the session that took over"
        );
        within("halting the laptop", laptop.daemon.halt()).await;
        within("halting the vm", vm.daemon.halt()).await;
    });
}

#[test]
fn the_device_ranked_second_waits_until_it_hears_from_the_first_and_takes_over_once_it_is_gone() {
    on_runtime(async {
        // One daemon, so it runs in a sandbox too: the device ranked first is never heard from, so a claim
        // of it could not have arrived, however long the device ranked second has waited its turn.
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, item, [first, second]) = workforce_with_an_auto_agent(&fixture);
        let repository = test_repository().await;
        let device = within(
            "starting the device ranked second",
            Device::start(&fixture, second, &events, &repository),
        )
        .await;

        // Its dispatcher passes the task over until it hears from the first: it has no turn to wait
        // out, after which it would start.
        let hears = format!(
            "coder waits for #{} until this device hears from {}, ranked ahead",
            item.short(),
            fixture.devices[first].key().fmt_short()
        );
        eventually(
            "the device ranked second waits to hear from the first",
            async || device.log.contains(&hears),
        )
        .await;
        assert!(
            work_sessions(&device.state(workforce).await, item).is_empty(),
            "the device ranked second waits to hear from the first"
        );

        // The device ranked first has not been heard from for longer than the lease.
        let lease = device.state(workforce).await.lease();
        device
            .daemon
            .backdate_presence(lease + Duration::from_secs(60));
        device
            .wait_for(workforce, "the device ranked second takes over", |state| {
                !work_sessions(state, item).is_empty()
            })
            .await;
        assert_eq!(
            work_sessions(&device.state(workforce).await, item)
                .into_iter()
                .map(|(_, on)| on)
                .collect::<Vec<_>>(),
            [fixture.devices[second].key()]
        );
        within("halting a device", device.daemon.halt()).await;
    });
}

#[test]
fn of_two_devices_that_could_start_an_item_the_first_by_rank_does_and_the_other_does_not() {
    on_runtime(async {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, item, [first, second]) = workforce_with_an_auto_agent(&fixture);
        let repository = test_repository().await;
        let devices = [
            within(
                "starting device 0",
                Device::start(&fixture, 0, &events, &repository),
            )
            .await,
            within(
                "starting device 1",
                Device::start(&fixture, 1, &events, &repository),
            )
            .await,
        ];
        // What the device ranked second passed over before it could hear of a claim.
        let passed_over = devices[second].log.count("coder has nothing to start");
        connect(&devices[0], &devices[1]).await;

        devices[first]
            .wait_for(workforce, "the device ranked first starts", |state| {
                !work_sessions(state, item).is_empty()
            })
            .await;
        assert!(
            !devices[first]
                .log
                .contains(&format!("coder waits its turn for #{}", item.short())),
            "the device ranked first does not wait"
        );
        let [(session, on)] = work_sessions(&devices[first].state(workforce).await, item)[..]
        else {
            panic!("one work session");
        };
        assert_eq!(on, fixture.devices[first].key());
        devices[second]
            .wait_for(workforce, "the claim reaches the other device", |state| {
                state.session(session).is_some()
            })
            .await;

        // The claim leaves the device ranked second nothing to start, so it has no turn left to wait
        // out, after which it would start.
        eventually(
            "the device ranked second passes the task over",
            async || devices[second].log.count("coder has nothing to start") > passed_over,
        )
        .await;
        for device in &devices {
            let state = device.state(workforce).await;
            assert_eq!(work_sessions(&state, item), [(session, on)]);
            assert!(state.session(session).unwrap().is_live());
        }
        for device in devices {
            within("halting a device", device.daemon.halt()).await;
        }
    });
}

/// A device whose daemon starts with a log from before the other one took over its session on a
/// task, and before `since` happened to the task: once it has synced, it leaves the task where it
/// is, in `expected`, although it hosts an agent that takes any open task.
fn a_returning_device_leaves_the_task(
    since: impl Fn(TaskId, SessionId) -> Vec<EventBody> + 'static,
    expected: TaskState,
) {
    on_runtime(async move {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (mut events, item, _) = workforce_with_an_auto_agent(&fixture);
        let mut state = fixture.state();
        for event in &events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        let started = fixture.apply(&mut state, 1, 3_000, start_session("coder", item));
        let on_vm = SessionId::from(started.id());
        let active = moved_by(item, TaskState::Active, on_vm);
        events.extend([started, fixture.apply(&mut state, 1, 3_001, active)]);
        let stale = events.clone();

        let daemon = Actor::Daemon(fixture.founder.key());
        let mut write = |at_ms, body| {
            let event = fixture.author_as(&state, 0, daemon.clone(), at_ms, body);
            state.receive(event.clone(), Trust::Untrusted).unwrap();
            events.push(event.clone());
            event
        };
        write(4_000, moved_by(item, TaskState::Open, on_vm));
        write(4_001, end_session(on_vm, EndReason::LeaseExpired));
        let takeover = write(4_002, start_session("coder", item)).id().into();
        write(4_003, moved_by(item, TaskState::Active, takeover));
        for (at_ms, body) in (4_004..).zip(since(item, takeover)) {
            write(at_ms, body);
        }

        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        // Longer than the test may take, so that only hearing from the laptop ends the wait.
        let vm = within(
            "starting the vm",
            Device::start_catching_up(&fixture, 1, &stale, &repository, Duration::from_secs(600)),
        )
        .await;
        connect(&laptop, &vm).await;
        vm.sync_now(workforce).await;
        eventually("the dispatcher of the vm looks for work", async || {
            vm.log.contains("coder has nothing to start")
        })
        .await;
        vm.sync_now(workforce).await;

        for device in [&laptop, &vm] {
            let state = device.state(workforce).await;
            assert_eq!(state.live_state(item), Some(expected));
            assert_eq!(reason(&state, on_vm), Some(EndReason::LeaseExpired));
            assert_eq!(
                work_sessions(&state, item).len(),
                2,
                "the vm started no session"
            );
        }
        within("halting the laptop", laptop.daemon.halt()).await;
        within("halting the vm", vm.daemon.halt()).await;
    });
}

fn any_commit() -> CommitId {
    CommitId::Git("0123456789abcdef0123456789abcdef01234567".parse().unwrap())
}

#[test]
fn a_returning_device_leaves_a_finished_task_done() {
    a_returning_device_leaves_the_task(
        |item, takeover| {
            vec![
                moved_by(item, TaskState::Review, takeover),
                submit_session(takeover, any_commit()),
                moved(item, TaskState::Done),
            ]
        },
        TaskState::Done,
    );
}

#[test]
fn a_returning_device_leaves_a_cancelled_task_cancelled() {
    a_returning_device_leaves_the_task(
        |item, takeover| {
            vec![
                moved(item, TaskState::Cancelled),
                end_session(takeover, EndReason::Cancelled),
            ]
        },
        TaskState::Cancelled,
    );
}

#[test]
fn a_returning_device_leaves_a_submission_in_review() {
    a_returning_device_leaves_the_task(
        |item, takeover| {
            vec![
                moved_by(item, TaskState::Review, takeover),
                submit_session(takeover, any_commit()),
            ]
        },
        TaskState::Review,
    );
}

#[test]
fn a_device_that_wakes_hears_what_the_other_did_before_it_starts_a_session() {
    on_runtime(async {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (mut events, item) = workforce_with_a_task(&fixture);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        // Longer than the test may take, so that only hearing from the laptop ends the wait.
        let vm = within(
            "starting the vm",
            Device::start_catching_up(&fixture, 1, &events, &repository, Duration::from_secs(600)),
        )
        .await;
        connect(&laptop, &vm).await;
        vm.sync_now(workforce).await;
        eventually("the vm caught up as it started", async || {
            vm.log.contains("dispatched: waiting for a change")
        })
        .await;

        // While the vm sleeps, the task is cancelled on the laptop, which the vm cannot reach at
        // first as it wakes: the laptop's daemon has a new address. The endpoint of the old one is
        // closed, as when its process ends, or it would answer the vm from the log it had.
        let old_node = within("a node", laptop.daemon.node()).await.unwrap();
        laptop.stop().await;
        within("closing the endpoint", old_node.endpoint().close()).await;
        let mut state = fixture.state();
        for event in &events {
            state.receive(event.clone(), Trust::Untrusted).unwrap();
        }
        events.push(fixture.apply(&mut state, 0, 4_000, moved(item, TaskState::Cancelled)));
        let laptop = within(
            "starting the laptop again",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        vm.daemon.slept(Duration::from_secs(60 * 60));

        let (started, ()) = tokio::join!(vm.start_session(workforce, item), async {
            eventually("the vm catches up after its sleep", async || {
                vm.log
                    .contains("catching up with the other devices, after 1 breaks")
            })
            .await;
            connect(&laptop, &vm).await;
            vm.sync_now(workforce).await;
        });

        started.expect_err("the task was cancelled while the vm slept");
        let state = vm.state(workforce).await;
        assert_eq!(state.live_state(item), Some(TaskState::Cancelled));
        assert!(work_sessions(&state, item).is_empty());
        within("halting the laptop", laptop.daemon.halt()).await;
        within("halting the vm", vm.daemon.halt()).await;
    });
}

#[test]
fn a_daemon_that_halts_closes_its_endpoint_and_lets_go_of_the_store() {
    on_runtime(async {
        if wf_core::testing::skip_in_sandbox("iroh needs the route socket") {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, _) = workforce_with_a_task(&fixture);
        let repository = test_repository().await;
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, &events, &repository),
        )
        .await;
        let vm = within(
            "starting the vm",
            Device::start(&fixture, 1, &events, &repository),
        )
        .await;
        connect(&laptop, &vm).await;
        laptop.sync_now(workforce).await;

        let closed = within("a node", vm.daemon.node())
            .await
            .unwrap()
            .endpoint()
            .closed();
        let log = vm.log.clone();
        let directory = vm.stop().await;
        within("the endpoint closes", closed).await;
        opened_once_let_go(&directory, workforce).await;
        assert!(!log.contains("Endpoint dropped without calling"));
        within("halting the laptop", laptop.daemon.halt()).await;
    });
}

#[test]
fn a_device_whose_session_was_taken_over_while_it_was_off_names_its_last_head_as_it_starts() {
    on_runtime(async {
        // One daemon, so it runs in a sandbox too: the takeover is in its log as it starts.
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let (events, item) = workforce_with_a_task(&fixture);
        let repository = test_repository().await;
        let vm = within(
            "starting the vm",
            Device::start(&fixture, 1, &events, &repository),
        )
        .await;
        let on_vm = vm.start_session(workforce, item).await.unwrap();
        vm.committed(workforce, item).await;
        let directory = vm.stop().await;

        let store = opened_once_let_go(&directory, workforce).await;
        let mut replica = Replica::open(store, workforce).unwrap();
        for body in [
            moved_by(item, TaskState::Open, on_vm),
            end_session(on_vm, EndReason::LeaseExpired),
        ] {
            let daemon = Actor::Daemon(fixture.founder.key());
            let now_ms = wf_store::now_ms();
            let event = fixture.author_as(replica.state(), 0, daemon, now_ms, body);
            replica.receive(event).unwrap();
        }
        drop(replica);

        let vm = within(
            "starting the vm again",
            Device::launch(&fixture, 1, directory, Duration::ZERO),
        )
        .await;
        vm.wait_for(workforce, "the vm names the last head", |state| {
            state.session(on_vm).unwrap().head().is_some()
        })
        .await;
        let state = vm.state(workforce).await;
        let head = state.session(on_vm).unwrap().head().unwrap();
        assert!(has_commit(&vm.bare(workforce), head));
        assert_eq!(state.live_state(item), Some(TaskState::Open));
        within("halting the vm", vm.daemon.halt()).await;
    });
}
