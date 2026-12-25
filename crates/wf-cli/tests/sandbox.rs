//! `wf sandbox`: nono, in which agents and checks run, set up and tried out.

use std::path::PathBuf;
use std::time::{Duration, Instant};

mod common;

use common::{BackgroundDaemon, HOLDING_SANDBOX, Sandbox, write_nono};

/// The machine config of `wf`.
fn config_path(wf: &Sandbox) -> PathBuf {
    wf.root.path().join("config/workforce/config.toml")
}

fn write_config(wf: &Sandbox, text: &str) {
    let config = config_path(wf);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(config, text).unwrap();
}

/// Has agents and checks run in a stand-in for nono, the shell script `text`.
fn confine_with(wf: &Sandbox, text: &str) {
    write_nono(&wf.bin, text);
    write_config(wf, "[sandbox]\nkind = \"nono\"\n");
}

/// A stand-in that holds.
fn holding() -> String {
    format!("{HOLDING_SANDBOX}exec \"$@\"\n")
}

#[test]
fn a_nono_that_holds_passes_the_probe_and_leaves_nothing_behind() {
    let wf = Sandbox::new();
    confine_with(&wf, &holding());
    let checked = wf.json(&["sandbox", "check"]);
    assert_eq!(checked[0]["nono"], "0.84.0");
    assert_eq!(checked[0]["profile"], serde_json::Value::Null);
    assert_eq!(checked[0]["reached_daemon"], false, "none runs");
    let data = wf.data.join("workforce");
    let left: Vec<_> = [data.clone(), data.join("keys")]
        .iter()
        .flat_map(|directory| std::fs::read_dir(directory).unwrap())
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains("probe"))
        .collect();
    assert_eq!(left, Vec::<String>::new());
}

#[test]
fn every_profile_the_config_names_is_tried_out_and_a_mistake_in_one_told_with_its_place() {
    let wf = Sandbox::new();
    confine_with(&wf, &holding());
    write_config(
        &wf,
        "[sandbox]\nkind = \"nono\"\n[sandbox.profiles]\ndefault = \"every\"\n\
         [agent.coder]\nsandbox_profile = \"own\"\n",
    );
    let profiles = wf.root.path().join("config/nono/profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    let write = |name: &str, text: &str| {
        std::fs::write(profiles.join(format!("{name}.json")), text).unwrap();
    };
    write("every", "{}");
    let missing = wf.fail(&["sandbox", "check"]);
    for said in ["`own`", "agent.coder.sandbox_profile"] {
        assert!(missing.contains(said), "{said}: {missing}");
    }

    write("own", "{}");
    let checked = wf.json(&["sandbox", "check"]);
    let named: Vec<_> = checked
        .as_array()
        .unwrap()
        .iter()
        .map(|checked| checked["profile"]["named_by"].as_str().unwrap())
        .collect();
    assert_eq!(
        named,
        ["sandbox.profiles.default", "agent.coder.sandbox_profile"]
    );

    write("own", "{\n  \"filesystem\": [,]\n}");
    let broken = wf.fail(&["sandbox", "check"]);
    assert!(
        broken.contains("own.json") && broken.contains("line 2"),
        "{broken}"
    );
    write("own", r#"{"platform_overrides": {}}"#);
    let refused = wf.fail(&["sandbox", "check"]);
    assert!(refused.contains("`platform_overrides`"), "{refused}");
}

#[test]
fn a_nono_newer_than_any_wf_was_tested_with_is_used_and_told_of() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    confine_with(&wf, &holding());
    assert!(!wf.run(&["status"]).contains("not tested with nono"));
    let nono = wf.bin.join("nono");
    let newer = std::fs::read_to_string(&nono)
        .unwrap()
        .replace("nono 0.84.0", "nono 0.99.0");
    std::fs::write(&nono, newer).unwrap();
    for told in [wf.run(&["sandbox", "check"]), wf.run(&["status"])] {
        assert!(told.contains("not tested with nono 0.99.0"), "{told}");
    }
}

#[test]
fn the_probe_says_what_nono_gets_wrong() {
    let wf = Sandbox::new();
    let hiding =
        |hidden: &str| HOLDING_SANDBOX.replace("*/keys/* | */outside | */other.sock", hidden);
    for (script, problem) in [
        (
            format!("{}exec \"$@\"\n", hiding("*/outside | */other.sock")),
            "can read wf's keys",
        ),
        (
            format!("{}exec \"$@\"\n", hiding("*/keys/* | */other.sock")),
            "can write outside its directory",
        ),
        (
            format!("{}exec \"$@\"\n", hiding("*/keys/* | */outside")),
            "can connect to other sockets",
        ),
        (
            format!("{HOLDING_SANDBOX}\"$@\"\nexit 0\n"),
            "exit code of the process is lost",
        ),
        (
            format!("{HOLDING_SANDBOX}exec \"$@\" >/dev/null 2>&1\n"),
            "output of the process does not arrive",
        ),
        (
            "echo no such sandbox here >&2\nexit 1\n".to_string(),
            "did not run. nono said: no such sandbox here",
        ),
    ] {
        confine_with(&wf, &script);
        let error = wf.fail(&["sandbox", "check"]);
        assert!(error.contains(problem), "{problem}: {error}");
    }
}

#[test]
fn init_has_agents_run_in_nono_and_shows_what_it_replaced() {
    let wf = Sandbox::new();
    write_config(
        &wf,
        "[sandbox]\ncommand = [\"~/sandbox\"]\n\n[check]\nmax_timeout = \"5m\"\n",
    );
    let refused = wf.fail(&["sandbox", "check"]);
    assert!(
        refused.contains("config.toml:2") && refused.contains("wf sandbox init"),
        "{refused}"
    );

    write_nono(&wf.bin, &holding());
    let said = wf.run(&["sandbox", "init"]);
    assert!(said.contains("command = [\"~/sandbox\"]"), "{said}");
    assert!(said.contains("nono 0.84.0 works"), "{said}");
    let written = std::fs::read_to_string(config_path(&wf)).unwrap();
    assert_eq!(
        written,
        "[sandbox]\nkind = \"nono\"\n\n[check]\nmax_timeout = \"5m\"\n"
    );

    let own = written.replace("\"nono\"\n", "\"nono\"\nlogin_proxy = false\n");
    write_config(&wf, &own);
    wf.run(&["sandbox", "init"]);
    let kept = std::fs::read_to_string(config_path(&wf)).unwrap();
    assert_eq!(kept, own, "what it says of nono stays");

    std::fs::remove_file(wf.bin.join("nono")).unwrap();
    let error = wf.fail(&["sandbox", "init"]);
    assert!(error.contains("nono is not installed"), "{error}");
}

#[test]
fn no_agent_starts_until_the_sandbox_is_set_up_and_holds() {
    let wf = Sandbox::new();
    wf.run(&["init", "--name", "demo"]);
    // Without an address of the principal in git, no work would start either.
    let (_, workforce) = wf_cli::workspace::require_workforce(&wf.repository).unwrap();
    let data = wf_daemon::DataDir::new(wf.data.join("workforce"));
    wf_vcs::testing::set_identity(&wf_vcs::bare_repository(&data.workforce(&workforce)));
    let _guard = BackgroundDaemon(&wf);
    wf.json(&["daemon", "start", "--no-network"]);
    /// The title of a fault and what it says.
    type Fault = (String, String);
    let faults = || -> Vec<Fault> {
        wf.json(&["inbox"])
            .as_array()
            .unwrap()
            .iter()
            .filter(|entry| entry["kind"] == "machine_fault")
            .map(|entry| {
                let text = |key: &str| entry[key].as_str().unwrap().to_string();
                (text("title"), text("what"))
            })
            .collect()
    };
    let wait_for = |what: &str, done: &dyn Fn(&[Fault]) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let found = faults();
            if done(&found) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}: {found:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    // A change of the log wakes the dispatcher, which reads the config again.
    let wake = |words: &str| wf.run(&["agent", "edit", "coder", "--instructions", words]);
    assert!(faults().is_empty(), "no agent is to run yet");

    wf.run(&[
        "agent",
        "add",
        "coder",
        "--harness",
        "claude-code",
        "--start",
        "auto",
    ]);
    wait_for("the missing sandbox", &|found| {
        matches!(found, [(title, what)]
            if title == "No sandbox is set up for agents" && what.contains("wf sandbox init"))
    });

    confine_with(&wf, "exec \"$@\"\n");
    wake("One");
    wait_for("what the probe found", &|found| {
        matches!(found, [(title, what)]
            if title == "The sandbox of agents does not work" && what.contains("can read wf's keys"))
    });

    confine_with(&wf, &holding());
    wake("Two");
    wait_for("the fault to clear", &|found| found.is_empty());
    wf.json(&["daemon", "stop"]);
}

/// With nono itself, for what a user does: set it up, and run the checks of the policy in it. What
/// nono lets through and what not is tested in `wf-nono`.
#[test]
fn checks_run_in_nono_once_it_is_set_up() {
    if wf_core::testing::skip_in_sandbox("a sandbox does not start in another") {
        return;
    }
    let path = std::env::var_os("PATH").unwrap();
    if !std::env::split_paths(&path).any(|directory| directory.join("nono").is_file()) {
        eprintln!("skipped: nono is not installed");
        return;
    }
    let wf = Sandbox::outside_temporary_files();
    wf_vcs::testing::init_repository(&wf.repository);
    wf.run(&["init", "--name", "demo"]);
    let run = |args: &[&str]| {
        let output = common::output(wf.command(args).env("PATH", &path));
        let printed = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&printed).into_owned(),
        )
    };
    let (set_up, said) = run(&["sandbox", "init"]);
    assert!(set_up, "{said}");

    let policy = wf.run(&["policy", "show"]);
    let file = wf.root.path().join("policy.toml");
    let outside = wf.root.path().join("outside");
    let checks = format!(
        "{policy}\n[[merge.check]]\nname = \"inside\"\nrun = [\"sh\", \"-c\", \"echo x > inside && git status\"]\n\
         \n[[merge.check]]\nname = \"config\"\nrun = [\"sh\", \"-c\", \"cat '{}'\"]\n\
         \n[[merge.check]]\nname = \"outside\"\nrun = [\"sh\", \"-c\", \"echo x > '{}'\"]\n",
        config_path(&wf).display(),
        outside.display()
    );
    std::fs::write(&file, checks).unwrap();
    wf.run(&["policy", "apply", file.to_str().unwrap()]);
    let (passed, said) = run(&["check"]);
    assert!(!passed, "{said}");
    assert!(
        said.contains("2 of 3 checks did not pass: config, outside"),
        "{said}"
    );
    assert!(!outside.exists());
}
