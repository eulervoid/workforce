//! A daemon in a test, on device 0 of a workforce with two devices, for the tests of the
//! runners that follow the target and the origin.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use wf_core::event::{Event, EventBody};
use wf_core::id::TaskId;
use wf_core::identity::Actor;
use wf_core::item::TaskState;
use wf_core::session::CommitId;
use wf_core::state::State;
use wf_core::testing::*;
use wf_net::Network;
use wf_store::{RedbStore, Replica};
use wf_vcs::GitCli;
use wf_vcs::testing::{TestRepository, git_in, ignore_machine_config, set_identity};

use super::SessionError;
use super::target::TargetAt;
use crate::{Daemon, DataDir, Launch, Loaded};

/// Merged unsigned, whatever the git config of the one running the tests says.
const MACHINE_CONFIG: &str =
    "[sandbox]\nkind = \"off\"\n\n[commits]\nmerge_signing = \"unsigned\"\n";

/// A daemon on device 0 of a workforce with two devices, whose `<wf>/git` has the `main` of
/// `repository`.
pub(super) struct Scene {
    directory: TempDir,
    pub(super) fixture: Fixture,
    pub(super) daemon: Arc<Daemon>,
    pub(super) loaded: Arc<Loaded>,
    pub(super) repository: TestRepository,
    pub(super) clock: u64,
}

impl Scene {
    pub(super) async fn new() -> Self {
        Self::looking(crate::Intervals::default()).await
    }

    /// A scene whose daemon looks for what nothing tells it as often as `intervals` say.
    pub(super) async fn looking(intervals: crate::Intervals) -> Self {
        ignore_machine_config();
        let directory = TempDir::new().unwrap();
        let fixture = Fixture::new(2);
        let workforce = fixture.workforce();
        let store_directory = directory.path().join(workforce.to_string());
        std::fs::create_dir_all(&store_directory).unwrap();
        let mut replica = Replica::open(
            RedbStore::open(store_directory.join(crate::data_dir::STORE_FILE)).unwrap(),
            workforce,
        )
        .unwrap();
        replica.receive(fixture.genesis.clone()).unwrap();
        drop(replica);
        let machine_config = directory.path().join("config.toml");
        std::fs::write(&machine_config, MACHINE_CONFIG).unwrap();
        let daemon = Daemon::start(
            Launch {
                data_dir: DataDir::new(directory.path().to_path_buf()),
                socket: directory.path().join("daemon.sock"),
                network: Network::Direct,
                harnesses: Default::default(),
                machine_config: Some(machine_config),
                wf_binary: None,
                machine: wf_nono::Machine::below(directory.path(), Default::default()),
                intervals: crate::Intervals {
                    // The other device has no daemon.
                    catch_up: Duration::ZERO,
                    ..intervals
                },
            },
            fixture.devices[0].clone(),
        )
        .await
        .unwrap();
        let loaded = daemon.workforce(workforce).await.unwrap();
        let scene = Self {
            directory,
            fixture,
            daemon,
            loaded,
            repository: TestRepository::new(),
            clock: 2_000,
        };
        set_identity(&scene.bare());
        scene.fetch("main", "refs/heads/main");
        scene
    }

    /// Adds `more` to the machine config, which the daemon reads anew where it needs it.
    pub(super) fn machine_config(&self, more: &str) {
        let path = self.directory.path().join("config.toml");
        std::fs::write(path, format!("{MACHINE_CONFIG}{more}")).unwrap();
    }

    /// Has the daemon sign merges as the git config of `<wf>/git` says, not unsigned, with
    /// `more` in the machine config.
    pub(super) fn signs_merges_as_configured(&self, more: &str) {
        let path = self.directory.path().join("config.toml");
        let config = format!(
            "[sandbox]\nkind = \"off\"\n\n[commits]\nmerge_signing = \"as_configured\"\n{more}"
        );
        std::fs::write(path, config).unwrap();
    }

    pub(super) fn bare(&self) -> PathBuf {
        self.daemon.bare_repository(self.fixture.workforce())
    }

    /// Fetches `branch` of the repository into `reference` of `<wf>/git`.
    pub(super) fn fetch(&self, branch: &str, reference: &str) {
        let source = self.repository.directory().display().to_string();
        let refspec = format!("+refs/heads/{branch}:{reference}");
        git_in(&self.bare(), &["fetch", "--quiet", &source, &refspec]);
    }

    /// A commit on `branch` of the repository, present in `<wf>/git` without moving `main`.
    pub(super) fn commit(&self, branch: &str) -> CommitId {
        let commit = self
            .repository
            .work(branch, &format!("{branch}.txt"), "x\n");
        self.fetch(branch, &format!("refs/test/{branch}"));
        commit
    }

    /// The principal pushes `branch` of the repository to `main`.
    pub(super) fn push(&self, branch: &str) {
        self.fetch(branch, "refs/heads/main");
    }

    /// A commit with the tree of `main` and no history, as a rewrite of the root leaves: in
    /// `<wf>/git`, without moving `main`.
    pub(super) fn rewritten(&self) -> CommitId {
        let bare = self.bare();
        let commit = git_in(
            &bare,
            &[
                "-c",
                "user.name=principal",
                "-c",
                "user.email=principal@example.com",
                "commit-tree",
                "main^{tree}",
                "-m",
                "rewritten",
            ],
        );
        git_in(&bare, &["update-ref", "refs/test/rewritten", &commit]);
        CommitId::Git(commit.parse().unwrap())
    }

    /// `main` of `<wf>/git` rewritten by a direct write of the ref, as no push can.
    pub(super) fn rewrite(&self) -> CommitId {
        let rewritten = self.rewritten();
        let bare = self.bare();
        git_in(
            &bare,
            &["update-ref", "refs/heads/main", &rewritten.to_string()],
        );
        rewritten
    }

    /// A commit on `parent` with its tree, made in `<wf>/git` without moving `main`.
    pub(super) fn commit_on(&self, parent: CommitId, name: &str) -> CommitId {
        let bare = self.bare();
        let commit = git_in(
            &bare,
            &[
                "-c",
                "user.name=principal",
                "-c",
                "user.email=principal@example.com",
                "commit-tree",
                &format!("{parent}^{{tree}}"),
                "-p",
                &parent.to_string(),
                "-m",
                name,
            ],
        );
        git_in(
            &bare,
            &["update-ref", &format!("refs/test/{name}"), &commit],
        );
        CommitId::Git(commit.parse().unwrap())
    }

    /// `main` rewritten below its tip, as a `git filter-branch` of its last commit leaves it:
    /// the same tree on the same parent, with a new message. In `<wf>/git` beside `main`, as
    /// the principal's push of it to another branch of `wf` puts it.
    pub(super) fn rewritten_below(&self) -> CommitId {
        let bare = self.bare();
        let commit = git_in(
            &bare,
            &[
                "-c",
                "user.name=principal",
                "-c",
                "user.email=principal@example.com",
                "commit-tree",
                "main^{tree}",
                "-p",
                "main^",
                "-m",
                "rewritten below the tip",
            ],
        );
        git_in(&bare, &["update-ref", "refs/heads/rewrite", &commit]);
        CommitId::Git(commit.parse().unwrap())
    }

    /// The log at a push on top of `main` of the repository, which a rewrite below the tip
    /// replaces; returns the push.
    pub(super) async fn pushed_on_main(&mut self) -> CommitId {
        self.tip_at_main().await;
        let pushed = self.commit("pushed");
        self.push("pushed");
        assert_eq!(self.follow().await, Some(pushed));
        pushed
    }

    /// An item in `review` with work submitted at `reviewed`.
    pub(super) async fn submitted(
        &mut self,
        reviewed: CommitId,
    ) -> (TaskId, wf_core::id::SessionId) {
        self.submitted_as(create("work"), reviewed).await
    }

    /// Like [`Scene::submitted`], on the item `created` makes.
    pub(super) async fn submitted_as(
        &mut self,
        created: EventBody,
        reviewed: CommitId,
    ) -> (TaskId, wf_core::id::SessionId) {
        let founder = self.fixture.founder_actor();
        self.write(0, founder.clone(), define_agent("coder")).await;
        let item: TaskId = self.write(0, founder.clone(), created).await.id().into();
        let session = self
            .write(0, founder.clone(), start_session("coder", item))
            .await
            .id()
            .into();
        let daemon = self.daemon_actor();
        self.write(0, daemon, moved(item, TaskState::Review)).await;
        self.write(0, founder, submit_session(session, reviewed))
            .await;
        (item, session)
    }

    pub(super) async fn adopt(&self, commit: CommitId) -> Result<(), SessionError> {
        self.daemon
            .adopt_target(
                self.fixture.workforce(),
                &self.loaded,
                &main_branch(),
                commit,
            )
            .await
    }

    pub(super) fn unrelated(&self) -> Option<crate::UnrelatedTarget> {
        self.faults().unrelated_targets.pop()
    }

    /// Waits for what the dispatcher does to the item to show in the state.
    pub(super) async fn wait_for(&self, what: &str, done: impl Fn(&State) -> bool) -> State {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let state = self.state().await;
            if done(&state) {
                return state;
            }
            assert!(tokio::time::Instant::now() < deadline, "{what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(super) fn main(&self) -> CommitId {
        self.head("main").expect("main is there")
    }

    /// Where `branch` of `<wf>/git` is, if it is there.
    pub(super) fn head(&self, branch: &str) -> Option<CommitId> {
        match GitCli::open(&self.bare()).unwrap().branch_head(branch) {
            Ok(head) => Some(head),
            Err(wf_vcs::VcsError::NoBranch(_)) => None,
            Err(error) => panic!("{error}"),
        }
    }

    pub(super) fn daemon_actor(&self) -> Actor {
        Actor::Daemon(self.fixture.founder.key())
    }

    /// Writes `body` as `actor` on device `device`.
    pub(super) async fn write(&mut self, device: usize, actor: Actor, body: EventBody) -> Event {
        self.clock += 1;
        let (signer, now) = (self.fixture.devices[device].clone(), self.clock);
        self.loaded
            .storage
            .with(move |replica| replica.author(&signer, actor, now, body))
            .await
            .unwrap()
            .unwrap()
    }

    pub(super) async fn state(&self) -> State {
        State::clone(&self.daemon.snapshot(&self.loaded).await.unwrap())
    }

    /// What device 1 writes on `state`, as it saw the log then: it wins a fork with anything
    /// written here after it.
    pub(super) fn written_apart(&self, state: &State, body: EventBody) -> Event {
        self.fixture
            .author_as(state, 1, self.daemon_actor(), self.clock, body)
    }

    pub(super) async fn receive(&self, event: Event) {
        self.loaded
            .storage
            .with(move |replica| replica.receive(event).map(|_| ()))
            .await
            .unwrap()
            .unwrap();
    }

    /// Where a pass leaves `main`, if at the tip.
    pub(super) async fn follow(&self) -> Option<CommitId> {
        match self.follow_target("main").await {
            TargetAt::Tip { at } => Some(at),
            TargetAt::Elsewhere
            | TargetAt::Awaited
            | TargetAt::Unrelated { .. }
            | TargetAt::Missing => None,
        }
    }

    /// Where a pass over `target` leaves it.
    pub(super) async fn follow_target(&self, target: &str) -> TargetAt {
        self.daemon
            .follow_target(self.fixture.workforce(), &self.loaded, &branch(target))
            .await
            .unwrap()
    }

    /// Sets merge mode `origin`, with a bare copy of the repository as the origin, and returns
    /// it. `repository` names the origin instead when given.
    pub(super) async fn origin_mode(&mut self, repository: Option<&str>) -> PathBuf {
        self.origin_mode_with(repository, "", "").await
    }

    /// Like [`Scene::origin_mode`], with more keys of `[merge]`, and `more` at the end of the
    /// policy, such as a `[[merge.check]]`.
    pub(super) async fn origin_mode_with(
        &mut self,
        repository: Option<&str>,
        merge_keys: &str,
        more: &str,
    ) -> PathBuf {
        let origin = wf_vcs::testing::origin_of(&self.repository);
        let named = repository.map_or_else(|| origin.display().to_string(), str::to_string);
        let source = wf_core::policy::DEFAULT_POLICY_TOML.replace(
            "mode = \"local\"",
            &format!("mode = \"origin\"\nrepository = \"{named}\"\n{merge_keys}"),
        ) + more;
        let state = self.state().await;
        let fixture = &self.fixture;
        let body = fixture.policy_set(&state, 0, self.clock + 1, &fixture.founder, &source);
        let founder = self.fixture.founder_actor();
        self.write(0, founder, body).await;
        if repository.is_none() {
            // The daemon fetches it at once; a fetch of the test's own after it then takes no
            // lock that one holds.
            let git = GitCli::open(&self.bare()).unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while git.origin_branch("main").unwrap().is_none() {
                assert!(tokio::time::Instant::now() < deadline, "the daemon fetches");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        origin
    }

    /// Someone moves `main` of the origin to `branch` of the repository, forced.
    pub(super) fn move_origin(&self, origin: &Path, branch: &str) {
        self.move_at_origin(origin, branch, "main");
    }

    /// Someone moves `target` of the origin to `branch` of the repository, forced.
    pub(super) fn move_at_origin(&self, origin: &Path, branch: &str, target: &str) {
        let refspec = format!("+refs/heads/{branch}:refs/heads/{target}");
        git_in(
            &self.repository.directory(),
            &["push", "--quiet", &origin.display().to_string(), &refspec],
        );
    }

    pub(super) async fn fetch_origin(&self) {
        let state = self.state().await;
        let followed = super::origin::followed_origin(&state, self.daemon.device())
            .expect("this device follows the origin");
        self.daemon
            .fetch_origin(self.fixture.workforce(), &self.loaded, followed)
            .await
            .unwrap();
    }

    /// The kind and text of each comment on `item`, oldest first.
    pub(super) async fn comments(
        &self,
        item: TaskId,
    ) -> Vec<(wf_core::event::CommentKind, String)> {
        let state = self.state().await;
        let Some(wf_core::item::TaskEntry::Live(live)) = state.task(item) else {
            panic!("the item is live");
        };
        let mut written: Vec<_> = live
            .item()
            .comments()
            .iter()
            .map(|(id, comment)| (comment.at, *id, comment.kind))
            .collect();
        written.sort_by_key(|(at, id, _)| (*at, *id));
        let mut comments = Vec::new();
        for (_, id, kind) in written {
            let event = self
                .loaded
                .storage
                .with(move |replica| {
                    wf_store::EventStore::event(replica.store(), &wf_core::id::EventId::from(id))
                        .unwrap()
                        .unwrap()
                })
                .await
                .unwrap();
            let EventBody::Commented(said) = event.content.body else {
                panic!("a comment");
            };
            comments.push((kind, said.text));
        }
        comments
    }

    /// What a notifier that has told of nothing yet tells of now, as it keeps it.
    pub(super) async fn announced(&self) -> serde_json::Value {
        self.machine_config("[notify]\ncommand = [\"true\"]\n");
        let directory = TempDir::new().unwrap();
        crate::notify::Notifier::load(directory.path(), wf_store::now_ms())
            .announce(&self.daemon, self.fixture.workforce(), &self.loaded)
            .await;
        std::fs::read(directory.path().join("announced.json")).map_or_else(
            |_| serde_json::json!([]),
            |announced| serde_json::from_slice(&announced).unwrap(),
        )
    }

    pub(super) fn faults(&self) -> crate::MachineFaults {
        self.daemon.faults.current_in(self.fixture.workforce())
    }

    /// The log names `main` of the repository as the tip, moved there by device 1.
    pub(super) async fn tip_at_main(&mut self) -> CommitId {
        let main = self.repository.main();
        let before = self.repository.work("before", "before.txt", "x\n");
        let actor = self.daemon_actor();
        self.write(1, actor, target_moved(main, before)).await;
        main
    }
}
