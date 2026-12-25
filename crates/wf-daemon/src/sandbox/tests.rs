use std::os::unix::fs::PermissionsExt;

use wf_nono::{ChosenProfile, NonoConfig};

use super::*;

/// Stands in for nono: runs what it is given as it is, and says what it was started with.
const NONO: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "nono 0.84.0"; exit; fi
while [ "$1" != -- ]; do shift; done
shift
echo "nono in $PWD, key ${OPENAI_API_KEY-none}, token ${CLAUDE_CODE_OAUTH_TOKEN-none}"
exec "$@"
"#;

/// A machine with a stand-in for nono, and an agent repository.
struct Machine {
    root: tempfile::TempDir,
    data_dir: DataDir,
    repository: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // As the profile names paths, with symlinks such as `/var` resolved.
        let path = root.path().canonicalize().unwrap();
        let data_dir = DataDir::new(path.join("data"));
        let repository = path.join("data/w1/repos/k3f9");
        for directory in [
            &repository,
            &data_dir.keys(),
            &data_dir.bin(),
            &path.join("data/w1/git"),
            &path.join("config"),
            &path.join("bin"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let nono = path.join("bin/nono");
        std::fs::write(&nono, NONO).unwrap();
        std::fs::set_permissions(&nono, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            root,
            data_dir,
            repository,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn sandbox(&self) -> Sandbox {
        let machine = wf_nono::Machine::below(&self.path(""), self.path("bin").into());
        let config = NonoConfig::default();
        let nono = Nono::find(&machine, config, &ChosenProfile::Default).unwrap();
        let version = nono.version().unwrap();
        Sandbox::Nono(Box::new(ProbedNono {
            key: nono.key(&version, Isolation::Shared).unwrap(),
            nono,
            isolation: Isolation::Shared,
            version,
        }))
    }

    /// Runs `agent` in the sandbox, and returns what it printed and the profile of nono.
    fn run(
        &self,
        harness: Option<KnownHarness>,
        environment: &EnvironmentConfig,
        agent: AcpAgentConfig,
    ) -> (String, serde_json::Value) {
        let access = Access {
            directory: &self.repository,
            git_directory: Some(&self.path("data/w1/git")),
            read: vec![self.path("log"), self.path("not-there")],
            socket: &self.path("data/daemon.sock"),
            approval_socket: None,
            data_dir: &self.data_dir,
            machine_config: Some(&self.path("config/config.toml")),
            harness,
        };
        std::fs::write(self.path("log"), "").unwrap();
        let profile_file = self.path("data/w1/sandbox/session.json");
        let confined = self
            .sandbox()
            .confine(&access, environment, agent, &profile_file)
            .unwrap();
        for word in confined.command.arguments() {
            assert!(!word.contains("the-"), "a login in the arguments: {word}");
        }
        for (name, value) in confined.command.environment() {
            assert!(!value.contains("the-"), "a login in {name}");
        }
        let output = std::process::Command::new(confined.command.command())
            .args(confined.command.arguments())
            .envs(confined.command.environment())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let written = std::fs::read(&profile_file).unwrap();
        (
            String::from_utf8(output.stdout).unwrap(),
            serde_json::from_slice(&written).unwrap(),
        )
    }
}

fn paths(list: &serde_json::Value) -> Vec<PathBuf> {
    serde_json::from_value(list.clone()).unwrap()
}

#[test]
fn nono_starts_the_agent_in_its_directory_and_is_told_what_it_needs() {
    let machine = Machine::new();
    let agent = AcpAgentConfig::new("sh")
        .arg("-c")
        .arg("echo \"$0 $WF_SESSION\"")
        .arg("with spaces")
        .env("WF_SESSION", "s1");
    let (printed, profile) = machine.run(None, &EnvironmentConfig::default(), agent);
    assert_eq!(
        printed,
        format!(
            "nono in {}, key none, token none\nwith spaces s1\n",
            machine.repository.display()
        )
    );

    let filesystem = &profile["filesystem"];
    let written = paths(&filesystem["allow"]);
    assert!(written.contains(&machine.repository), "{written:?}");
    let read = paths(&filesystem["read"]);
    for path in ["log", "data/bin", "data/w1/git"] {
        assert!(read.contains(&machine.path(path)), "{path}: {read:?}");
    }
    assert!(!read.contains(&machine.path("not-there")), "{read:?}");
    for config in wf_vcs::config::global_configs() {
        let written = config
            .canonicalize()
            .map_or(true, |path| read.contains(&path));
        assert!(written, "{}: {read:?}", config.display());
    }
    assert_eq!(
        paths(&filesystem["unix_socket"]),
        [machine.path("data/daemon.sock")]
    );
    let denied = paths(&filesystem["deny"]);
    for path in ["data/keys", "data/*/principal.key", "config"] {
        assert!(denied.contains(&machine.path(path)), "{path}: {denied:?}");
    }
}

#[test]
fn a_harness_keeps_its_state_in_its_directory_of_wfs_which_it_can_write() {
    let machine = Machine::new();
    let agent = AcpAgentConfig::new("sh")
        .arg("-c")
        .arg("echo \"$CLAUDE_CONFIG_DIR\"");
    let (printed, profile) = machine.run(
        Some(KnownHarness::ClaudeCode),
        &EnvironmentConfig::default(),
        agent,
    );
    let home = machine.data_dir.harness_home(KnownHarness::ClaudeCode);
    assert!(
        printed.ends_with(&format!("\n{}\n", home.display())),
        "{printed}"
    );
    assert!(paths(&profile["filesystem"]["allow"]).contains(&home));
}

#[test]
fn a_login_is_given_to_nothing_that_is_started() {
    let machine = Machine::new();
    let environment = EnvironmentConfig {
        set: [("OPENAI_API_KEY".to_string(), "the-key".to_string())].into(),
        ..EnvironmentConfig::default()
    };
    // One that wf was given for the harness counts as well.
    let agent = AcpAgentConfig::new("true").env("CLAUDE_CODE_OAUTH_TOKEN", "the-token");
    let (printed, profile) = machine.run(None, &environment, agent);
    assert!(printed.contains("key none, token none"), "{printed}");
    assert_eq!(
        profile["network"]["credentials"],
        serde_json::json!(["claude_code_oauth_token", "openai_api_key"])
    );
}

#[test]
fn what_is_allowed_is_only_asked_without_a_sandbox() {
    let machine = Machine::new();
    for sandbox in [machine.sandbox(), Sandbox::External] {
        for mode in [
            PermissionMode::Allow,
            PermissionMode::Ask,
            PermissionMode::Deny,
        ] {
            assert_eq!(sandbox.permissions(mode), mode);
        }
    }
    let off = |mode| Sandbox::Off.permissions(mode);
    assert_eq!(off(PermissionMode::Allow), PermissionMode::Ask);
    assert_eq!(off(PermissionMode::Deny), PermissionMode::Deny);
}

#[test]
fn every_harness_is_given_its_directory() {
    let home = Path::new("/data/harness/x");
    for harness in KnownHarness::ALL {
        let variables = harness_variables(harness, home);
        assert!(!variables.is_empty(), "{harness:?}");
        for (name, value) in variables {
            assert!(
                value.is_empty() || Path::new(&value).starts_with(home),
                "{harness:?} {name}={value}"
            );
        }
    }
}

#[test]
fn the_login_help_names_where_the_harness_keeps_its_state_and_how_to_move_it() {
    let home = Path::new("/data/harness/x");
    for harness in KnownHarness::ALL {
        let help = login_help(harness, home, &EnvironmentConfig::default()).unwrap();
        let (variable, _) = harness_variables(harness, home)[0].clone();
        for part in [
            variable,
            "nono profile",
            "[environment] set",
            "/data/harness/x",
        ] {
            assert!(help.contains(part), "{harness:?} names {part}: {help}");
        }
    }
}

#[test]
fn there_is_no_login_help_when_the_config_moves_the_harness_directory() {
    let home = Path::new("/data/harness/x");
    for harness in KnownHarness::ALL {
        let (variable, _) = harness_variables(harness, home)[0];
        let set = EnvironmentConfig {
            set: [(variable.to_string(), "/home/ada/.harness".to_string())].into(),
            ..EnvironmentConfig::default()
        };
        let inherited = EnvironmentConfig {
            inherit: vec![variable.to_string()],
            ..EnvironmentConfig::default()
        };
        assert_eq!(login_help(harness, home, &set), None, "{harness:?}");
        assert_eq!(login_help(harness, home, &inherited), None, "{harness:?}");
    }
}
