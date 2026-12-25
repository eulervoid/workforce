//! Commits between the daemons of two devices, the whole way: the daemon that lacks a commit the
//! log names runs `git fetch` through `wf git-bridge` (the real binary), over `wf/git/1`, to the
//! other daemon's `git upload-pack` on its bare repository.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use wf_core::id::{SessionId, WorkforceId};
use wf_core::session::{CommitId, EndReason};
use wf_core::testing::*;
use wf_daemon::client::DaemonClient;
use wf_daemon::data_dir::STORE_FILE;
use wf_daemon::{Daemon, DataDir, Launch};
use wf_net::Network;
use wf_store::{RedbStore, Replica};
use wf_vcs::GitCli;
use wf_vcs::testing::{TestRepository, git_in};

mod common;

use common::on_runtime;

/// The binary that is the bridge `git fetch` runs.
const WF: &str = env!("CARGO_BIN_EXE_wf");

struct Device {
    directory: TempDir,
    daemon: Arc<Daemon>,
    socket: PathBuf,
}

impl Device {
    /// Its fetches run `bridge` in place of `wf git-bridge`, given the same way.
    async fn start(fixture: &Fixture, device: usize, bridge: &Path) -> Self {
        wf_vcs::testing::ignore_machine_config();
        let directory = TempDir::new().unwrap();
        let store_directory = directory.path().join(fixture.workforce().to_string());
        std::fs::create_dir_all(&store_directory).unwrap();
        let mut replica = Replica::open(
            RedbStore::open(store_directory.join(STORE_FILE)).unwrap(),
            fixture.workforce(),
        )
        .unwrap();
        replica.receive(fixture.genesis.clone()).unwrap();
        drop(replica);
        let socket = directory.path().join("daemon.sock");
        let daemon = Daemon::start(
            Launch {
                data_dir: DataDir::new(directory.path().to_path_buf()),
                socket: socket.clone(),
                network: Network::Direct,
                harnesses: Default::default(),
                machine_config: None,
                wf_binary: Some(bridge.to_path_buf()),
                machine: wf_nono::Machine::below(directory.path(), Default::default()),
                intervals: Default::default(),
            },
            fixture.devices[device].clone(),
        )
        .await
        .unwrap();
        tokio::spawn(Arc::clone(&daemon).serve(std::future::pending()));
        common::serving(&socket).await;
        Self {
            directory,
            daemon,
            socket,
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

/// Puts `commit` of `repository` into the bare repository at `bare` with no ref reaching it, as
/// a head rewritten away leaves it.
fn give_unreachable(bare: &Path, repository: &TestRepository, branch: &str) {
    let source = repository.directory().display().to_string();
    git_in(
        bare,
        &[
            "fetch",
            "--quiet",
            &source,
            &format!("+{branch}:refs/heads/scratch"),
        ],
    );
    git_in(bare, &["update-ref", "-d", "refs/heads/scratch"]);
}

/// Waits until `check` holds, for up to 30 seconds.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..300 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{what} did not happen");
}

#[test]
fn a_head_named_on_one_device_is_fetched_by_the_other_over_wf_git() {
    on_runtime(async {
        if wf_core::testing::skip_without_iroh() {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, Path::new(WF)),
        )
        .await;
        let vm = within("starting the vm", Device::start(&fixture, 1, Path::new(WF))).await;
        let (laptop_node, vm_node) = (
            within("the laptop's node", laptop.daemon.node())
                .await
                .unwrap(),
            within("the vm's node", vm.daemon.node()).await.unwrap(),
        );
        laptop_node.remember(vm_node.local_addr());
        vm_node.remember(laptop_node.local_addr());

        // The vm's session ends with a head that only the vm's repository has, and no ref reaches.
        let repository = TestRepository::new();
        let head = repository.work("wf/work", "a.txt", "a\n");
        eventually("the vm's bare repository is made", || {
            vm.bare(workforce).join("HEAD").is_file()
        })
        .await;
        give_unreachable(&vm.bare(workforce), &repository, "wf/work");
        let mut client = vm.client().await;
        let item = within(
            "authoring on the vm",
            blocking(move || {
                client.author(workforce, define_agent("coder")).unwrap();
                let item: wf_core::id::TaskId = client
                    .author(workforce, create("work on the vm"))
                    .unwrap()
                    .id()
                    .into();
                let session: SessionId = client
                    .author(workforce, start_session("coder", item))
                    .unwrap()
                    .id()
                    .into();
                client
                    .author(
                        workforce,
                        end_session_at(session, EndReason::Released, head),
                    )
                    .unwrap();
                item
            }),
        )
        .await;

        let laptop_bare = laptop.bare(workforce);
        eventually(
            "the head arrives on the laptop as the branch of the item",
            || {
                GitCli::open(&laptop_bare)
                    .and_then(|git| git.branch_head(&wf_vcs::task_branch(item)))
                    .is_ok_and(|branch| branch == head)
            },
        )
        .await;
        let mut client = laptop.client().await;
        let awaited = within(
            "asking the laptop what it awaits",
            blocking(move || client.awaited_commits(workforce).unwrap()),
        )
        .await;
        assert!(awaited.is_empty(), "{awaited:?}");

        // What the vm has is served by id, whether a ref reaches it or not; what it lacks is
        // refused with a clear error.
        let worktree = repository.worktree_path("wf/work");
        repository.write(&worktree, "b.txt", "b\n");
        let rewritten = repository.commit(&worktree, "rewritten away");
        give_unreachable(&vm.bare(workforce), &repository, "wf/work");
        within(
            "fetching the rewritten commit",
            laptop
                .daemon
                .fetch_commit_from(workforce, vm.daemon.device(), rewritten),
        )
        .await
        .unwrap();
        assert!(
            GitCli::open(&laptop_bare)
                .unwrap()
                .has_commit(rewritten)
                .unwrap()
        );
        let unknown = CommitId::Git(wf_core::session::GitOid::from_bytes([9; 20]));
        let refused = within(
            "fetching the unknown commit",
            laptop
                .daemon
                .fetch_commit_from(workforce, vm.daemon.device(), unknown),
        )
        .await
        .expect_err("the vm does not have it");
        let message = wf_core::error_chain(&refused);
        assert!(
            message.contains(&format!("does not have commit {}", unknown.short())),
            "{message}"
        );
    });
}

#[test]
fn a_join_without_a_daemon_leaves_a_repository_with_the_branches_of_the_device_it_joined_through() {
    on_runtime(async {
        if wf_core::testing::skip_without_iroh() {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let repository = TestRepository::new();
        let laptop = within(
            "starting the laptop",
            Device::start(&fixture, 0, Path::new(WF)),
        )
        .await;
        eventually("the laptop's bare repository is made", || {
            laptop.bare(workforce).join("HEAD").is_file()
        })
        .await;
        let source = repository.directory().display().to_string();
        git_in(
            &laptop.bare(workforce),
            &["fetch", "--quiet", &source, "main:refs/heads/main"],
        );

        let node = wf_net::Node::start(&fixture.devices[1], Network::Direct)
            .await
            .unwrap();
        let laptop_node = within("the laptop's node", laptop.daemon.node())
            .await
            .unwrap();
        node.remember(laptop_node.local_addr());
        laptop_node.remember(node.local_addr());
        let directory = TempDir::new().unwrap();
        let state = fixture.state();
        within(
            "building the repository",
            wf_daemon::build_joined_repository(
                &node,
                Path::new(WF),
                directory.path(),
                workforce,
                &state.policy().unwrap().policy.merge,
                laptop.daemon.device(),
            ),
        )
        .await
        .unwrap();
        node.shutdown().await;
        let bare = GitCli::open(&wf_vcs::bare_repository(directory.path())).unwrap();
        assert_eq!(bare.branch_head("main").unwrap(), repository.main());
    });
}

#[test]
fn a_daemon_that_halts_stops_a_fetch_whose_bridge_does_not_end() {
    on_runtime(async {
        if wf_core::testing::skip_without_iroh() {
            return;
        }
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let scratch = TempDir::new().unwrap();
        // A bridge that does not notice that the daemon hung up. It says which process it is.
        let started = scratch.path().join("started");
        let bridge = scratch.path().join("bridge");
        let script = format!(
            "#!/bin/sh\necho $$ > {0}.new && mv {0}.new {0}\nexec sleep 120\n",
            started.display()
        );
        std::fs::write(&bridge, script).unwrap();
        std::fs::set_permissions(&bridge, std::fs::Permissions::from_mode(0o755)).unwrap();
        let laptop = within("starting the laptop", Device::start(&fixture, 0, &bridge)).await;

        // The log names a commit the laptop lacks, so it asks the vm.
        let mut client = laptop.client().await;
        within(
            "authoring on the laptop",
            blocking(move || {
                client.author(workforce, define_agent("coder")).unwrap();
                let item = client.author(workforce, create("work")).unwrap().id();
                let session = client
                    .author(workforce, start_session("coder", item.into()))
                    .unwrap()
                    .id();
                let missing = CommitId::Git(wf_core::session::GitOid::from_bytes([9; 20]));
                let ended = end_session_at(session.into(), EndReason::Released, missing);
                client.author(workforce, ended).unwrap();
            }),
        )
        .await;
        eventually("the bridge starts", || started.is_file()).await;
        let process: libc::pid_t = std::fs::read_to_string(&started)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        within("halting the laptop", laptop.daemon.halt()).await;
        eventually("the bridge is stopped", || {
            // SAFETY: signal 0 only asks whether the process is there.
            unsafe { libc::kill(process, 0) != 0 }
        })
        .await;
    });
}
