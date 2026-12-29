//! A second principal works in the workforce end to end (SPEC §14, Joining): the owner invites
//! `@bob`, bob joins from a data directory of his own, defines an agent, and his daemon runs it on
//! an item the owner created; the work merges into the owner's target. Real daemons in this
//! process, one per machine, the real `wf` binary for the commands, and a scripted agent in place
//! of a harness.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tracing::instrument::WithSubscriber;
use wf_core::name::HarnessName;
use wf_daemon::{Daemon, DataDir, Launch};
use wf_harness::AcpAgentConfig;
use wf_net::Network;
use wf_vcs::testing::{git_in, init_repository, set_identity};

mod common;

use common::{DaemonLog, LOG_TAIL, Sandbox, fake_agent, short};

/// The fake agents run without a sandbox, and merges are not signed: the daemons run in this process,
/// where the signing the git config of the machine asks for may not work.
const MACHINE_CONFIG: &str =
    "[sandbox]\nkind = \"off\"\n\n[commits]\nmerge_signing = \"unsigned\"\n";

/// How long a wait for the daemons may take: a sync, a fetch over `wf/git/1`, a session and a
/// merge, on a loaded machine.
const WAIT_LIMIT: Duration = Duration::from_secs(60);

/// One machine: a sandbox for its `wf` commands and its daemon.
struct Machine {
    wf: Sandbox,
    daemon: Arc<Daemon>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    log: DaemonLog,
}

/// A test that fails tells what the daemon was doing.
impl Drop for Machine {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if std::thread::panicking() {
            eprintln!(
                "the end of the daemon log of device {}:\n{}",
                self.daemon.device().fmt_short(),
                self.log.tail(LOG_TAIL)
            );
        }
    }
}

impl Machine {
    fn data(&self) -> DataDir {
        DataDir::new(self.wf.data.join("workforce"))
    }

    /// Starts the daemon of `wf`, whose device key is there already, with the harness `fake-<agent>`
    /// for each agent and script of `scripts`.
    async fn start(wf: Sandbox, scripts: &[(&str, &str)]) -> Self {
        std::fs::write(wf.root.path().join("config.toml"), MACHINE_CONFIG).unwrap();
        let data = DataDir::new(wf.data.join("workforce"));
        let device = data.device_or_create().unwrap();
        let mut harnesses = BTreeMap::new();
        for (agent, script) in scripts {
            let path = wf.root.path().join(format!("script-{agent}.txt"));
            std::fs::write(&path, script).unwrap();
            harnesses.insert(
                HarnessName::new(format!("fake-{agent}")).unwrap(),
                AcpAgentConfig::new(fake_agent())
                    .env("FAKE_AGENT_SCRIPT", path.to_string_lossy())
                    .env("WF_BIN", env!("CARGO_BIN_EXE_wf"))
                    .env("XDG_DATA_HOME", wf.data.to_string_lossy())
                    .env("USER", "ada")
                    .env("FAKE_AGENT_REOPENS", "resume"),
            );
        }
        let socket = wf.root.path().join("run/workforce/daemon.sock");
        let log = DaemonLog::default();
        let dispatch = log.dispatch();
        let daemon = Daemon::start(
            Launch {
                data_dir: data,
                socket: socket.clone(),
                network: Network::Direct,
                harnesses,
                machine_config: Some(wf.root.path().join("config.toml")),
                // The bridge `git fetch` runs over `wf/git/1`.
                wf_binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_wf"))),
                machine: wf_nono::Machine::below(wf.root.path(), Default::default()),
                intervals: Default::default(),
            },
            device,
        )
        .with_subscriber(dispatch.clone())
        .await
        .unwrap();
        let (shutdown, signal) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(
            Arc::clone(&daemon)
                .serve(async {
                    let _ = signal.await;
                })
                .with_subscriber(dispatch),
        );
        common::serving(&socket).await;
        Self {
            wf,
            daemon,
            shutdown: Some(shutdown),
            log,
        }
    }

    /// Runs `wf` with `args` off the runtime's threads, which serve the daemons, and returns
    /// its JSON.
    async fn json(&self, args: &[&str]) -> Value {
        let mut command = self.wf.command(args);
        command.arg("--json");
        let ran = format!("wf {args:?}");
        let output = tokio::task::spawn_blocking(move || common::output(&mut command))
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{ran} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        value["data"].clone()
    }

    /// Runs `wf` with `args` and returns what it printed.
    async fn text(&self, args: &[&str]) -> String {
        let mut command = self.wf.command(args);
        let ran = format!("wf {args:?}");
        let output = tokio::task::spawn_blocking(move || common::output(&mut command))
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{ran} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs `wf` with `args`, which fails, and returns what it said.
    async fn fail(&self, args: &[&str]) -> String {
        let mut command = self.wf.command(args);
        let ran = format!("wf {args:?}");
        let output = tokio::task::spawn_blocking(move || common::output(&mut command))
            .await
            .unwrap();
        assert!(!output.status.success(), "{ran} should fail");
        String::from_utf8(output.stderr).unwrap()
    }

    /// wf's bare repository of the workforce, where the daemon merges.
    fn bare(&self) -> PathBuf {
        let (_, workforce) = wf_cli::workspace::require_workforce(&self.wf.repository).unwrap();
        wf_vcs::bare_repository(&self.data().workforce(&workforce))
    }
}

/// Waits until `check` holds, polling it, for up to [`WAIT_LIMIT`].
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + WAIT_LIMIT;
    while Instant::now() < deadline {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{what} did not happen within {WAIT_LIMIT:?}");
}

/// The owner's machine: a workforce in a git repository whose work merges without review, its
/// workforce file pushed to the target, and its daemon.
async fn owner() -> Machine {
    let wf = Sandbox::new();
    init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo", "--device-name", "adas-laptop"]);
    let policy = wf.run(&["policy", "show"]);
    let path = wf.root.path().join("unreviewed-policy.toml");
    std::fs::write(
        &path,
        policy.replace("review = \"manual\"\n", "review = \"none\"\n"),
    )
    .unwrap();
    wf.run(&["policy", "apply", path.to_str().unwrap()]);
    git_in(&wf.repository, &["add", ".workforce.toml"]);
    git_in(&wf.repository, &["commit", "--quiet", "-m", "workforce"]);
    git_in(&wf.repository, &["push", "--quiet"]);
    Machine::start(wf, &[]).await
}

/// Lets the nodes of the two machines find each other, as relays and address lookup do on the
/// internet.
async fn connect(one: &Machine, other: &Machine) {
    let one_node = one.daemon.node().await.unwrap();
    let other_node = other.daemon.node().await.unwrap();
    one_node.remember(other_node.local_addr());
    other_node.remember(one_node.local_addr());
}

const BOBS_AGENT: &str = "\
say One word is enough.
tool Write hello.txt
sh echo hi > hello.txt && git add hello.txt && git commit -q -m \"add hello\"
wf comment {item} \"wrote the file\"
wf work submit --note \"all done\"
";

// Multi-threaded: the daemons serve on the runtime while the test waits on them.
#[tokio::test(flavor = "multi_thread")]
async fn a_member_joins_and_their_agent_works_an_item_of_the_owner_into_the_owners_target() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let invite = ada.json(&["invite", "member", "bob"]).await;
    let code = invite["code"].as_str().unwrap().to_string();
    let bob = Machine::start(Sandbox::new(), &[("coder", BOBS_AGENT)]).await;
    connect(&ada, &bob).await;

    // Bob joins through his daemon, which keeps his device key; his principal key stays with
    // the CLI, in his data directory.
    let joined = bob.json(&["join", &code, "--name", "bobs-laptop"]).await;
    assert_eq!(joined["principal"], "@bob", "{joined}");
    let (_, workforce) = wf_cli::workspace::require_workforce(&bob.wf.repository).unwrap();
    let bob_key = bob
        .data()
        .principal(&workforce)
        .unwrap()
        .expect("bob's principal key is kept");
    assert_eq!(
        joined["principal_key"].as_str().map(PathBuf::from),
        Some(bob.data().principal_key(&workforce))
    );
    let bob_of = |members: Value| {
        members
            .as_array()
            .unwrap()
            .iter()
            .find(|member| member["handle"] == "@bob")
            .cloned()
    };
    wait_for("the owner lists bob with his device", || async {
        bob_of(ada.json(&["members"]).await)
            .is_some_and(|member| member["devices"][0] == "bobs-laptop")
    })
    .await;
    let bob_seen = bob_of(ada.json(&["members"]).await).unwrap();
    assert_eq!(bob_seen["principal"], bob_key.key().to_string());
    assert_eq!(bob_seen["role"], "member");
    assert_eq!(bob_seen["flags"], Value::Array(Vec::new()));

    // A member invites their own devices, but not other members.
    let refused = bob.fail(&["invite", "member", "carol"]).await;
    assert!(
        refused.contains("only an owner invites a member"),
        "{refused}"
    );

    // The founder makes bob an owner: he renames the workforce and invites, until it is taken back.
    let refused = bob.fail(&["owner", "add", "@bob"]).await;
    assert!(refused.contains("only the founder"), "{refused}");
    let added = ada.json(&["owner", "add", "@bob"]).await;
    assert_eq!(added["message"], "@bob is an owner now");
    assert!(added["event"].is_string(), "{added}");
    let role_of_bob = |members: Value| bob_of(members).map(|member| member["role"].clone());
    wait_for("bob hears that he is an owner", || async {
        role_of_bob(bob.json(&["members"]).await) == Some("owner".into())
    })
    .await;
    bob.json(&["rename", "bobs demo"]).await;
    bob.json(&["invite", "member", "carol"]).await;
    wait_for("the founder sees bob's name for the workforce", || async {
        ada.json(&["status"]).await["name"] == "bobs demo"
    })
    .await;
    ada.json(&["owner", "remove", "bob"]).await;
    wait_for("bob hears that he is no owner any more", || async {
        role_of_bob(bob.json(&["members"]).await) == Some("member".into())
    })
    .await;
    let refused = bob.fail(&["rename", "mine"]).await;
    assert!(refused.contains("only an owner renames"), "{refused}");
    assert_eq!(ada.json(&["status"]).await["name"], "bobs demo");

    bob.json(&[
        "agent",
        "add",
        "coder",
        "--harness",
        "fake-coder",
        "--harness-unknown-here",
    ])
    .await;
    let item = ada
        .json(&["task", "add", "--open", "--title", "Add hello"])
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    ada.json(&["sync"]).await;
    let bobs_laptop = bob;
    let (ada, bob, item) = (&ada, &bobs_laptop, item.as_str());
    wait_for("the item reaches bob", || async move {
        bob.json(&["task", "list"])
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|listed| listed["title"] == "Add hello")
    })
    .await;
    wait_for("bob's repository has the target", || async move {
        wf_vcs::GitCli::open(&bob.bare())
            .and_then(|git| git.branch_head("main"))
            .is_ok()
    })
    .await;
    // He joined without a checkout to copy one from.
    set_identity(&bob.bare());

    let started = bob
        .json(&["session", "start", short(item), "--agent", "coder"])
        .await;
    assert!(started["session"].is_string(), "{started}");
    wait_for("the owner sees the item merged", || async move {
        ada.json(&["task", "show", short(item)]).await["state"] == "done"
    })
    .await;
    wait_for("the owner's target has bob's work", || async move {
        std::process::Command::new("git")
            .arg("-C")
            .arg(ada.bare())
            .args(["cat-file", "-e", "main:hello.txt"])
            .status()
            .is_ok_and(|status| status.success())
    })
    .await;

    // Transcripts are open to every member: the owner watches the session of bob's agent.
    let session = started["session"].as_str().unwrap();
    let watched = ada
        .text(&["session", "watch", session, "--no-follow", "--raw"])
        .await;
    assert!(watched.contains("@bob/coder"), "{watched}");
    assert!(watched.contains("wrote the file"), "{watched}");

    // `wf blame` asks bob's device for the transcript and for what the block changed.
    wait_for("the owner's checkout has bob's work", || async move {
        ada.json(&["status"]).await;
        ada.wf.repository.join("hello.txt").is_file()
    })
    .await;
    let line = ada.json(&["blame", "hello.txt:1"]).await;
    assert_eq!(
        line["passage"]["before"][0]["text"], "One word is enough.",
        "{line}"
    );

    let shown = ada.json(&["task", "show", short(item)]).await;
    let agents: Vec<&str> = shown["activity"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["by"]["kind"] == "agent")
        .map(|entry| entry["by"]["label"].as_str().unwrap())
        .collect();
    // The session's comment, its moves and its end, all by bob's agent in that session.
    assert!(!agents.is_empty(), "{shown}");
    assert!(
        agents.iter().all(|label| label.starts_with("@bob/coder/")),
        "{agents:?}"
    );
    let authors = git_in(&ada.bare(), &["log", "--format=%an", "main"]);
    assert!(
        authors.lines().any(|author| author == "@bob/coder"),
        "{authors}"
    );

    // Once bob's device is gone, and nothing of the transcript was kept, the task and the
    // reports are still told, and which device did not answer.
    let (_, workforce) = wf_cli::workspace::require_workforce(&ada.wf.repository).unwrap();
    let copies = ada.data().transcript_copies(&workforce);
    bob.daemon.halt().await;
    drop(bobs_laptop);
    std::fs::remove_dir_all(copies).unwrap();
    let line = ada.json(&["blame", "hello.txt:1"]).await;
    assert_eq!(line["passage"], Value::Null, "{line}");
    assert_eq!(line["not_found_in"][0]["why"], "no_answer", "{line}");
    assert_eq!(line["not_found_in"][0]["device"], "bobs-laptop", "{line}");
    assert_eq!(
        line["sessions"][0]["reports"][0]["text"], "wrote the file",
        "{line}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_join_that_failed_writes_no_workforce_file_and_can_be_repeated() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let invite = ada.json(&["invite", "device"]).await;
    let code = invite["code"].as_str().unwrap();
    let vm = Machine::start(Sandbox::new(), &[]).await;
    let workforce_file = vm.wf.repository.join(".workforce.toml");

    // The two machines cannot find each other yet.
    let error = vm.fail(&["join", code, "--name", "vm"]).await;
    assert!(error.contains("could not join through"), "{error}");
    assert!(!workforce_file.exists());

    connect(&ada, &vm).await;
    let joined = vm.json(&["join", code, "--name", "vm"]).await;
    assert!(workforce_file.is_file());
    assert_eq!(joined["name"], "vm");
    assert_eq!(joined["kept_profile"], Value::Null, "{joined}");
    assert_eq!(joined["has_target"], true, "{joined}");

    // Run again with other flags, it says what the machine is called and that they were not used.
    let again = ["join", code, "--name", "desktop", "--agent", "coder=1"];
    let said = vm.text(&again).await;
    assert!(said.contains(" as vm "), "{said}");
    assert!(said.contains("were not used"), "{said}");
    let joined = vm.json(&again).await;
    assert_eq!(joined["name"], "vm");
    assert_eq!(joined["kept_profile"]["agents"], serde_json::json!({}));
}

/// Joins a machine called `name` to the workforce of `owner`, and waits until the owner has it.
async fn joined(owner: &Machine, name: &str) -> Machine {
    let invite = owner.json(&["invite", "device"]).await;
    let code = invite["code"].as_str().unwrap();
    let machine = Machine::start(Sandbox::new(), &[]).await;
    connect(owner, &machine).await;
    machine.json(&["join", code, "--name", name]).await;
    wait_for("the owner lists the machine", || async {
        device(owner, name).await.is_some()
    })
    .await;
    machine
}

/// What `wf device list` on `machine` says of the device called `name`.
async fn device(machine: &Machine, name: &str) -> Option<Value> {
    let devices = machine.json(&["device", "list"]).await;
    let mut devices = devices.as_array().unwrap().iter();
    devices.find(|device| device["name"] == name).cloned()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_machine_is_listed_as_removed_and_learns_of_it_at_its_next_sync() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let vm = joined(&ada, "vm").await;

    // It refuses the machine it runs on, one that is not there, and to run without the principal
    // key.
    let error = ada.fail(&["device", "remove", "adas-laptop"]).await;
    assert!(error.contains("cannot remove itself"), "{error}");
    let error = ada.fail(&["device", "remove", "server"]).await;
    assert!(error.contains("no device `server`"), "{error}");
    let error = vm.fail(&["device", "remove", "adas-laptop"]).await;
    assert!(error.contains("no principal key"), "{error}");

    let removed = ada.json(&["device", "remove", "vm"]).await;
    assert_eq!(removed["name"], "vm", "{removed}");
    assert_eq!(removed["principal"], "@ada", "{removed}");
    assert_eq!(removed["not_synced"], Value::Null, "{removed}");
    assert_eq!(removed["unreached"], serde_json::json!([]), "{removed}");
    let warning = removed["key_warning"].as_str().unwrap();
    assert!(warning.contains("wf fork --new-principal"), "{warning}");

    let listed = device(&ada, "vm").await.unwrap();
    assert_eq!(listed["presence"], "removed", "{listed}");
    assert_eq!(listed["removed_by"], "@ada", "{listed}");
    let error = ada.fail(&["device", "remove", "vm"]).await;
    assert!(error.contains("removed already"), "{error}");

    let error = vm.fail(&["sync"]).await;
    assert!(error.contains("could not sync"), "{error}");
    let status = vm.text(&["status"]).await;
    assert!(
        status.contains("@ada removed this machine from the workforce"),
        "{status}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_does_not_answer_is_removed_and_the_removal_says_so() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let lost = joined(&ada, "lost").await;
    let vm = joined(&ada, "vm").await;
    lost.daemon.halt().await;
    vm.daemon.halt().await;

    let removed = ada.json(&["device", "remove", "lost"]).await;
    assert!(removed["not_synced"].is_string(), "{removed}");
    assert_eq!(removed["unreached"][0]["device"], "vm", "{removed}");
    assert_eq!(removed["unreached"].as_array().unwrap().len(), 1);
    let listed = device(&ada, "lost").await.unwrap();
    assert_eq!(listed["presence"], "removed", "{listed}");
}

/// Joins the principal `handle` with a machine called `name` to the workforce of `owner`, and
/// waits until the owner has it.
async fn joined_member(owner: &Machine, handle: &str, name: &str) -> Machine {
    let invite = owner.json(&["invite", "member", handle]).await;
    let code = invite["code"].as_str().unwrap();
    let machine = Machine::start(Sandbox::new(), &[]).await;
    connect(owner, &machine).await;
    machine.json(&["join", code, "--name", name]).await;
    wait_for("the owner lists the machine", || async {
        device(owner, name).await.is_some()
    })
    .await;
    machine
}

/// What `wf members` on `machine` says of `handle`.
async fn member(machine: &Machine, handle: &str) -> Value {
    let members = machine.json(&["members"]).await;
    let mut members = members.as_array().unwrap().iter();
    members
        .find(|member| member["handle"] == handle)
        .cloned()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_member_is_listed_as_removed_and_what_waited_on_them_waits_on_the_owner() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let bob = joined_member(&ada, "bob", "bobs-laptop").await;

    // It refuses one who is no member, the founder, and to run for one who is no owner.
    let error = ada.fail(&["members", "remove", "@carol"]).await;
    assert!(error.contains("no member `@carol`"), "{error}");
    let error = ada.fail(&["members", "remove", "@ada"]).await;
    assert!(error.contains("founder"), "{error}");
    let error = bob.fail(&["members", "remove", "@ada"]).await;
    assert!(error.contains("only an owner removes a member"), "{error}");

    let task = ada
        .json(&["task", "add", "--open", "--title", "Add hello"])
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    ada.json(&["comment", short(&task), "@bob which port?", "--block"])
        .await;
    let inbox = ada.text(&["inbox"]).await;
    assert!(!inbox.contains("blocker"), "{inbox}");

    let removed = ada.json(&["members", "remove", "@bob"]).await;
    assert_eq!(removed["member"], "@bob", "{removed}");
    assert_eq!(removed["devices"], serde_json::json!(["bobs-laptop"]));
    assert_eq!(removed["not_synced"], serde_json::json!([]), "{removed}");
    assert_eq!(removed["unreached"], serde_json::json!([]), "{removed}");
    assert_eq!(removed["blockers_for_owners"], 1, "{removed}");
    let stays_open = removed["stays_open"].to_string();
    assert!(stays_open.contains("the origin"), "{stays_open}");
    assert!(stays_open.contains("logins you share"), "{stays_open}");

    let listed = member(&ada, "@bob").await;
    assert_eq!(listed["removed"]["by"], "@ada", "{listed}");
    assert!(listed["removed"]["at"].is_string(), "{listed}");
    assert_eq!(listed["devices"], serde_json::json!(["bobs-laptop"]));
    assert_eq!(member(&ada, "@ada").await["removed"], Value::Null);
    let shown = ada.text(&["members"]).await;
    assert!(shown.contains("@bob (removed)"), "{shown}");
    assert!(shown.contains("removed by @ada at"), "{shown}");
    let machine = device(&ada, "bobs-laptop").await.unwrap();
    assert_eq!(machine["presence"], "removed", "{machine}");
    let inbox = ada.text(&["inbox"]).await;
    assert!(inbox.contains("blocker"), "{inbox}");
    assert!(inbox.contains("Add hello"), "{inbox}");

    let error = ada.fail(&["members", "remove", "@bob"]).await;
    assert!(error.contains("removed already"), "{error}");
    let error = ada.fail(&["invite", "member", "bob"]).await;
    assert!(error.contains("who was removed"), "{error}");

    let error = bob.fail(&["sync"]).await;
    assert!(error.contains("could not sync"), "{error}");
    let status = bob.text(&["status"]).await;
    assert!(
        status.contains("@ada removed this machine from the workforce"),
        "{status}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_whose_machine_does_not_answer_is_removed_and_the_removal_says_so() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let bob = joined_member(&ada, "bob", "bobs-laptop").await;
    let vm = joined(&ada, "vm").await;
    bob.daemon.halt().await;
    vm.daemon.halt().await;

    // By the start of their key, as `wf members` shows it.
    let key = member(&ada, "@bob").await["principal"].clone();
    let removed = ada
        .json(&["members", "remove", &key.as_str().unwrap()[..10]])
        .await;
    assert_eq!(removed["member"], "@bob", "{removed}");
    assert_eq!(removed["not_synced"][0]["device"], "bobs-laptop");
    assert_eq!(removed["not_synced"].as_array().unwrap().len(), 1);
    assert_eq!(removed["unreached"][0]["device"], "vm", "{removed}");
    assert_eq!(removed["unreached"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_member_goes_on_with_a_new_key_on_the_machine_they_had() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let bob = joined_member(&ada, "bob", "bobs-laptop").await;
    let (_, workforce) = wf_cli::workspace::require_workforce(&bob.wf.repository).unwrap();
    let key_of_bob = || bob.data().principal(&workforce).unwrap().unwrap().key();
    let old_key = key_of_bob();

    // As far as this machine knows it was not removed. Tried before the removal, as the daemon may
    // learn of that by itself at any moment after it.
    let invite = ada.json(&["invite", "device"]).await;
    let code = invite["code"].as_str().unwrap();
    let error = bob.fail(&["join", code, "--name", "bobs-desk"]).await;
    assert!(error.contains("wf sync"), "{error}");

    bob.json(&["agent", "add", "coder", "--harness", "claude-code"])
        .await;
    let task = ada
        .json(&["task", "add", "--open", "--title", "Add hello"])
        .await["id"]
        .as_str()
        .unwrap()
        .to_string();
    ada.json(&["comment", short(&task), "@bob which port?", "--block"])
        .await;
    wait_for("the owner has bob's agent", || async {
        ada.text(&["agent", "list"]).await.contains("coder")
    })
    .await;

    let error = ada.fail(&["invite", "member", "ada", "--replace"]).await;
    assert!(error.contains("wf fork --new-principal"), "{error}");
    let error = bob.fail(&["invite", "member", "ada", "--replace"]).await;
    assert!(error.contains("only an owner replaces the key"), "{error}");

    let invite = ada.json(&["invite", "member", "@bob", "--replace"]).await;
    assert_eq!(invite["removed"]["member"], "@bob", "{invite}");
    assert_eq!(member(&ada, "@bob").await["removed"]["by"], "@ada");
    let error = ada.fail(&["invite", "member", "bob", "--replace"]).await;
    assert!(error.contains("is taken"), "{error}");
    let code = invite["code"].as_str().unwrap();
    // The machine learns of its removal from whoever refuses it.
    bob.fail(&["sync"]).await;

    let joined = bob.json(&["join", code, "--name", "bobs-desk"]).await;
    assert_eq!(joined["principal"], "@bob", "{joined}");
    assert_eq!(joined["replaces_key"], true, "{joined}");
    assert_eq!(joined["name"], "bobs-desk", "{joined}");
    let new_key = key_of_bob();
    assert_ne!(new_key, old_key);

    wait_for("the owner lists the machine again", || async {
        let machine = device(&ada, "bobs-desk").await;
        machine.is_some_and(|machine| machine["presence"] != "removed")
    })
    .await;
    let listed = member(&ada, "@bob").await;
    assert_eq!(listed["principal"], new_key.to_string(), "{listed}");
    assert_eq!(listed["removed"], Value::Null, "{listed}");
    assert_eq!(
        listed["replaced_keys"][0]["principal"],
        old_key.to_string(),
        "{listed}"
    );
    let members = ada.json(&["members"]).await;
    assert_eq!(members.as_array().unwrap().len(), 2, "{members}");

    // The blocker and the agent are of the new key, which signs.
    let inbox = bob.text(&["inbox"]).await;
    assert!(inbox.contains(short(&task)), "{inbox}");
    let agents = bob.text(&["agent", "list"]).await;
    assert!(agents.contains("@bob/coder"), "{agents}");
    let status = bob.text(&["status"]).await;
    assert!(!status.contains("removed this machine"), "{status}");
    bob.json(&["invite", "device"]).await;
    bob.json(&[
        "task",
        "add",
        "--open",
        "--title",
        "Written with the new key",
    ])
    .await;
    wait_for("the owner has what bob writes", || async {
        let tasks = ada.text(&["task", "list"]).await;
        tasks.contains("Written with the new key")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_machine_joins_again_with_a_new_invite() {
    if wf_core::testing::skip_without_iroh() {
        return;
    }
    let ada = owner().await;
    let vm = joined(&ada, "vm").await;
    let invite = ada.json(&["invite", "device"]).await;
    let from_before = invite["code"].as_str().unwrap();
    ada.json(&["device", "remove", "vm"]).await;
    vm.fail(&["sync"]).await;

    let error = vm.fail(&["join", from_before, "--name", "vm"]).await;
    assert!(error.contains("takes a new one"), "{error}");

    let invite = ada.json(&["invite", "device"]).await;
    let code = invite["code"].as_str().unwrap();
    let joined = vm.json(&["join", code, "--name", "vm-again"]).await;
    assert_eq!(joined["name"], "vm-again", "{joined}");
    assert_eq!(joined["principal_key"], Value::Null, "{joined}");
    let error = vm.fail(&["invite", "device"]).await;
    assert!(error.contains("no principal key"), "{error}");
    vm.json(&[
        "task",
        "add",
        "--open",
        "--title",
        "Written after it came back",
    ])
    .await;
    wait_for("the owner has what the machine writes", || async {
        let tasks = ada.text(&["task", "list"]).await;
        tasks.contains("Written after it came back")
    })
    .await;
    let machine = device(&ada, "vm-again").await.unwrap();
    assert_ne!(machine["presence"], "removed", "{machine}");
}
