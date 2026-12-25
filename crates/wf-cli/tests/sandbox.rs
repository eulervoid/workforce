//! `wf sandbox`: the command agents and checks are confined with, set up and tried out.

use std::path::PathBuf;
use std::time::{Duration, Instant};

mod common;

use common::{BackgroundDaemon, HOLDING_SANDBOX, Sandbox, write_script};

/// The machine config of `wf`.
fn config_path(wf: &Sandbox) -> PathBuf {
    wf.root.path().join("config/workforce/config.toml")
}

/// Has the machine config run agents and checks in a script that ends in `text`, and returns it.
fn confine_with(wf: &Sandbox, text: &str) -> PathBuf {
    let script = wf.root.path().join("scripts/sandbox");
    write_script(&script, text);
    let config = config_path(wf);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        config,
        format!("[sandbox]\ncommand = [\"{}\"]\n", script.display()),
    )
    .unwrap();
    script
}

#[test]
fn a_command_that_holds_passes_the_probe_and_leaves_nothing_behind() {
    let wf = Sandbox::new();
    let script = confine_with(&wf, &format!("{HOLDING_SANDBOX}exec \"$@\"\n"));
    let checked = wf.json(&["sandbox", "check"]);
    assert_eq!(checked[0]["command"], script.to_str().unwrap());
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
fn the_probe_says_what_a_command_gets_wrong() {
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
            "did not run. It said: no such sandbox here",
        ),
    ] {
        confine_with(&wf, &script);
        let error = wf.fail(&["sandbox", "check"]);
        assert!(error.contains(problem), "{problem}: {error}");
    }
}

#[test]
fn init_writes_a_script_and_the_config_and_keeps_an_edited_script() {
    let wf = Sandbox::new();
    let config = config_path(&wf);
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        &config,
        "[sandbox]\nkind = \"off\"\n\n[check]\nmax_timeout = \"5m\"\n",
    )
    .unwrap();
    // The `PATH` of the tests has no nono, which the script says when it is tried out.
    let error = wf.fail(&["sandbox", "init"]);
    assert!(error.contains("nono is not installed"), "{error}");
    let script = config.with_file_name("sandbox").join("nono");
    assert_eq!(
        std::fs::read_to_string(&config).unwrap(),
        format!(
            "[sandbox]\ncommand = [\"{}\"]\n\n[check]\nmax_timeout = \"5m\"\n",
            script.display()
        )
    );

    let template = std::fs::read_to_string(&script).unwrap();
    let edited = format!("{template}# mine\n");
    std::fs::write(&script, &edited).unwrap();
    let error = wf.fail(&["sandbox", "init"]);
    assert!(error.contains("differs from the preset"), "{error}");
    assert_eq!(std::fs::read_to_string(&script).unwrap(), edited);
    wf.fail(&["sandbox", "init", "--force"]);
    assert_eq!(std::fs::read_to_string(&script).unwrap(), template);
}

#[test]
fn init_writes_the_preset_it_is_given_and_says_what_agents_see_of_logins() {
    let wf = Sandbox::new();
    let script = config_path(&wf).with_file_name("sandbox").join("nono");
    // It fails after it wrote the script, as the `PATH` of the tests has no nono.
    let init = |preset: &[&str]| {
        let args = [&["sandbox", "init", "--force"], preset].concat();
        let output = common::output(&mut wf.command(&args));
        let said = String::from_utf8(output.stdout).unwrap();
        (said, std::fs::read_to_string(&script).unwrap())
    };
    let (said, proxied) = init(&["nono-login-proxy"]);
    assert!(said.contains("agents see a placeholder"), "{said}");
    assert!(proxied.contains("\nlogin_proxy=yes\n"));
    assert_eq!(init(&[]), (said, proxied.clone()), "the default");

    let (said, plain) = init(&["nono"]);
    assert!(said.contains("agents see the real value"), "{said}");
    assert_eq!(
        plain,
        proxied.replace("\nlogin_proxy=yes\n", "\nlogin_proxy=no\n")
    );
    assert_ne!(plain, proxied);

    let error = wf.fail(&["sandbox", "init", "fence"]);
    for preset in ["nono-login-proxy", "nono"] {
        assert!(error.contains(preset), "{error}");
    }
    assert_eq!(std::fs::read_to_string(&script).unwrap(), plain);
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

    // The same command, whose script was fixed.
    confine_with(&wf, &format!("{HOLDING_SANDBOX}exec \"$@\"\n"));
    wake("Two");
    wait_for("the fault to clear", &|found| found.is_empty());
    wf.json(&["daemon", "stop"]);
}
