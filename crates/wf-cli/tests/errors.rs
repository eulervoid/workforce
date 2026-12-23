//! How `wf` tells an error: what is wrong, for which workforce and what to do about it, each on
//! lines of its own.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Sandbox, short};
use wf_core::event::{EVENT_VERSION, Event};
use wf_core::identity::DeviceSigner;
use wf_store::{Commit, EventStore, RedbStore};

/// Stops the daemon when the test ends, also when it fails.
struct StopsTheDaemon<'a>(&'a Sandbox);

impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = common::output(&mut self.0.command(&["daemon", "stop"]));
    }
}

/// A workforce on this machine: its id and where its store is.
fn workforce(sandbox: &Sandbox) -> (String, PathBuf) {
    sandbox.run(&["init", "--name", "demo"]);
    let id = sandbox.json(&["status"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let store = sandbox.data.join("workforce").join(&id).join("store.redb");
    (id, store)
}

/// The genesis in the store at `path`, as the event version before this one wrote it.
fn older_genesis(path: &Path) -> Event {
    let genesis = RedbStore::open(path)
        .unwrap()
        .log_since(0)
        .unwrap()
        .remove(0);
    let mut content = genesis.content;
    content.v = EVENT_VERSION - 1;
    let device_key = path.ancestors().nth(2).unwrap().join("keys/device.key");
    let secret: [u8; 32] = data_encoding::HEXLOWER
        .decode(
            std::fs::read_to_string(device_key)
                .unwrap()
                .trim()
                .as_bytes(),
        )
        .unwrap()
        .try_into()
        .unwrap();
    Event::sign_content(content, &DeviceSigner::from_bytes(&secret).unwrap()).unwrap()
}

/// Makes the store at `path` one of the event version before this one.
fn make_older(path: &Path) {
    let older = older_genesis(path);
    std::fs::remove_file(path).unwrap();
    RedbStore::open(path)
        .unwrap()
        .commit(Commit {
            append: &[older],
            ..Commit::default()
        })
        .unwrap();
}

fn older_version_error(id: &str, named_by: &str) -> String {
    format!(
        "error: this workforce was written by an older wf (event version {})

  workforce  {}, from {named_by}

  to move it to this version:
    1. stop the daemon, if it runs:  wf daemon stop
    2. export it with the older wf:  wf export > old.jsonl
    3. sign it again with this one:  wf import --resign old.jsonl
",
        EVENT_VERSION - 1,
        short(id)
    )
}

#[test]
fn a_workforce_of_an_older_event_version_is_told_with_what_to_do_without_a_daemon() {
    let sandbox = Sandbox::new();
    let (id, store) = workforce(&sandbox);
    make_older(&store);
    assert_eq!(
        sandbox.fail(&["status"]),
        older_version_error(&id, ".workforce.toml")
    );

    let below = sandbox.repository.join("src/deep");
    std::fs::create_dir_all(&below).unwrap();
    let output = common::output(sandbox.command(&["status"]).current_dir(&below));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        older_version_error(&id, "../../.workforce.toml")
    );
}

/// The line of the daemon log that says why it does not serve a workforce.
fn not_served(sandbox: &Sandbox) -> String {
    let log = sandbox.data.join("workforce/daemon.log");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if let Some(line) = text.lines().find(|line| line.contains("not serving")) {
            return line.to_owned();
        }
        assert!(Instant::now() < deadline, "the daemon says nothing: {text}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_workforce_of_an_older_event_version_is_told_the_same_by_a_running_daemon() {
    let sandbox = Sandbox::new();
    let (id, store) = workforce(&sandbox);
    make_older(&store);
    let _stops = StopsTheDaemon(&sandbox);
    sandbox.run(&["daemon", "start", "--no-network"]);
    assert_eq!(
        sandbox.fail(&["status"]),
        older_version_error(&id, ".workforce.toml")
    );

    let logged = not_served(&sandbox);
    assert!(logged.contains("written by an older wf"), "{logged}");
    assert!(
        logged.contains("`wf import --resign old.jsonl`"),
        "{logged}"
    );
    assert!(!logged.contains("away"), "{logged}");
}

#[test]
fn a_damaged_store_is_to_be_moved_away() {
    let sandbox = Sandbox::new();
    let (_, store) = workforce(&sandbox);
    std::fs::write(&store, vec![7; 8192]).unwrap();
    let advice = format!("move {} away", store.display());
    let error = sandbox.fail(&["status"]);
    assert!(error.contains(&format!("  2. {advice}\n")), "{error}");

    let _stops = StopsTheDaemon(&sandbox);
    sandbox.run(&["daemon", "start", "--no-network"]);
    let logged = not_served(&sandbox);
    assert!(logged.contains(&advice), "{logged}");
    assert!(!logged.contains("--resign"), "{logged}");
}

#[test]
fn an_export_of_an_older_event_version_is_to_be_signed_again() {
    let sandbox = Sandbox::new();
    let (_, store) = workforce(&sandbox);
    let older = older_genesis(&store).encode().unwrap();
    let mut line: serde_json::Value =
        serde_json::from_str(sandbox.run(&["export"]).lines().next().unwrap()).unwrap();
    line["event"] = data_encoding::BASE64.encode(&older).into();
    std::fs::write(sandbox.repository.join("old.jsonl"), line.to_string()).unwrap();
    assert_eq!(
        sandbox.fail(&["import", "old.jsonl"]),
        format!(
            "error: the event on line 1 does not decode: an event of version {}, written by an older wf

  sign the export again as a new workforce:  wf import --resign old.jsonl
",
            EVENT_VERSION - 1
        )
    );
}
