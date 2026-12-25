use std::os::unix::fs::PermissionsExt;

use wf_core::id::EventId;

use super::*;

/// A machine with a sandbox script that hands on what it runs, and an agent repository.
struct Machine {
    root: tempfile::TempDir,
    data_dir: DataDir,
    repository: PathBuf,
    script: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        // As the access file names paths, with symlinks such as `/var` resolved.
        let path = root.path().canonicalize().unwrap();
        let data_dir = DataDir::new(path.join("data"));
        let repository = path.join("data/w1/repos/k3f9");
        let script = path.join("elsewhere/sandbox");
        for directory in [
            &repository,
            &data_dir.keys(),
            &data_dir.bin(),
            &path.join("data/w1/git"),
            &path.join("config"),
            &path.join("elsewhere"),
        ] {
            std::fs::create_dir_all(directory).unwrap();
        }
        let machine = Self {
            root,
            data_dir,
            repository,
            script,
        };
        machine.write_script("exec \"$@\"");
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn write_script(&self, text: &str) {
        std::fs::write(&self.script, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&self.script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn find(&self, words: &[&str]) -> Result<SandboxCommand, SandboxFault> {
        SandboxCommand::find(
            &SandboxCommandConfig {
                command: words.iter().map(ToString::to_string).collect(),
            },
            Vec::new(),
        )
    }

    fn sandbox(&self) -> Sandbox {
        Sandbox::Command(self.find(&[self.script.to_str().unwrap()]).unwrap())
    }

    /// Runs `agent` in the sandbox, and returns what it printed and the access file.
    fn run(
        &self,
        harness: Option<KnownHarness>,
        agent: AcpAgentConfig,
    ) -> (String, serde_json::Value) {
        let access = Access {
            workforce: Some(WorkforceId::from(EventId::of(b"workforce"))),
            directory: &self.repository,
            git_directory: Some(&self.path("data/w1/git")),
            read: vec![self.path("log"), self.path("not-there")],
            socket: &self.path("data/daemon.sock"),
            approval_socket: None,
            data_dir: &self.data_dir,
            machine_config: Some(&self.path("config/config.toml")),
            harness,
            report_config_files: None,
        };
        std::fs::write(self.path("log"), "").unwrap();
        let access_file = self.path("data/w1/sandbox/session.json");
        let wrapped = self.sandbox().wrap(&access, agent, &access_file).unwrap();
        let output = std::process::Command::new(wrapped.command())
            .args(wrapped.arguments())
            .envs(wrapped.environment())
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let written = std::fs::read(&access_file).unwrap();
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
fn the_command_starts_the_agent_in_its_directory_and_is_told_what_it_needs() {
    let machine = Machine::new();
    machine.write_script("echo \"in $PWD with $WF_SANDBOX_ACCESS\"\nexec \"$@\"");
    let agent = AcpAgentConfig::new("sh")
        .arg("-c")
        .arg("echo \"$0 $WF_SESSION\"")
        .arg("with spaces")
        .env("WF_SESSION", "s1");
    let (printed, access) = machine.run(None, agent);
    assert_eq!(
        printed,
        format!(
            "in {} with {}\nwith spaces s1\n",
            machine.repository.display(),
            machine.path("data/w1/sandbox/session.json").display()
        )
    );

    assert_eq!(access["directory"], machine.repository.to_str().unwrap());
    assert_eq!(paths(&access["write"]), Vec::<PathBuf>::new());
    let read = paths(&access["read"]);
    for path in ["log", "data/bin", "data/w1/git"] {
        assert!(read.contains(&machine.path(path)), "{path}: {read:?}");
    }
    assert!(read.iter().all(|path| path.exists()), "{read:?}");
    for config in wf_vcs::config::global_configs() {
        let written = config
            .canonicalize()
            .map_or(true, |path| read.contains(&path));
        assert!(written, "{}: {read:?}", config.display());
    }
    assert_eq!(
        paths(&access["sockets"]),
        [machine.path("data/daemon.sock")]
    );
    let denied = paths(&access["deny"]["read_write"]);
    for path in ["data/keys", "data/*/principal.key", "config"] {
        assert!(denied.contains(&machine.path(path)), "{path}: {denied:?}");
    }
    let not_written = paths(&access["deny"]["write"]);
    assert!(not_written.contains(&machine.script), "{not_written:?}");
    assert!(
        not_written.iter().any(|path| path.ends_with("git")),
        "{not_written:?}"
    );
}

#[test]
fn a_harness_keeps_its_state_in_its_directory_of_wfs_which_it_can_write() {
    let machine = Machine::new();
    let agent = AcpAgentConfig::new("sh")
        .arg("-c")
        .arg("echo \"$CLAUDE_CONFIG_DIR\"");
    let (printed, access) = machine.run(Some(KnownHarness::ClaudeCode), agent);
    let home = machine.data_dir.harness_home(KnownHarness::ClaudeCode);
    assert_eq!(printed, format!("{}\n", home.display()));
    assert_eq!(paths(&access["write"]), [home]);
}

#[test]
fn a_script_behind_a_link_is_denied_as_the_link_and_as_what_it_leads_to() {
    let machine = Machine::new();
    let link = machine.path("link");
    std::os::unix::fs::symlink(&machine.script, &link).unwrap();
    let command = machine.find(&[link.to_str().unwrap()]).unwrap();
    let access = command.access_file(&Access {
        workforce: None,
        directory: &machine.repository,
        git_directory: None,
        read: Vec::new(),
        socket: Path::new("/run/wf.sock"),
        approval_socket: None,
        data_dir: &machine.data_dir,
        machine_config: None,
        harness: None,
        report_config_files: None,
    });
    assert!(access.deny.write.contains(&link));
    assert!(access.deny.write.contains(&machine.script));
}

#[test]
fn a_sandbox_is_another_one_once_its_script_or_an_argument_changed() {
    let machine = Machine::new();
    let script = machine.script.to_str().unwrap();
    let key = |words: &[&str]| Sandbox::Command(machine.find(words).unwrap()).key();
    let first = key(&[script]);
    assert_eq!(key(&[script]), first);
    assert_ne!(key(&[script, "--strict"]), first);
    // A script that is given to a shell, and not started itself.
    let given = key(&["sh", script]);
    machine.write_script("# edited\nexec \"$@\"");
    assert_ne!(key(&[script]), first);
    assert_ne!(key(&["sh", script]), given);
}

#[test]
fn a_command_that_cannot_be_run_is_a_fault() {
    let machine = Machine::new();
    let script = machine.script.to_str().unwrap();
    std::fs::set_permissions(&machine.script, std::fs::Permissions::from_mode(0o644)).unwrap();
    for name in [script, "/nonexistent/sandbox", "no-such-sandbox-on-path"] {
        let fault = machine.find(&[name]).unwrap_err();
        assert!(fault.to_string().contains(name), "{fault}");
    }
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
            "sandbox command",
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
