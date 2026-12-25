//! What wf hands nono, and which profiles and logins it refuses. Nothing here starts nono: a
//! program that only answers `--version` stands in for it.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};
use wf_nono::{
    AccessRules, ChosenProfile, Confined, Isolation, Machine, Nono, NonoConfig, NonoError,
    ProfileName, Variable,
};

/// A home with a nono in it, and what wf denies.
struct Home {
    _directory: tempfile::TempDir,
    machine: Machine,
}

impl Home {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        for path in ["work", "keys", "config", "bin", "state"] {
            std::fs::create_dir(root.join(path)).unwrap();
        }
        let machine = Machine::below(&root, root.join("bin").into());
        let home = Self {
            _directory: directory,
            machine,
        };
        home.program("bin/nono", "#!/bin/sh\necho nono 0.84.0\n");
        home
    }

    fn path(&self, below: &str) -> PathBuf {
        self.machine.home.join(below)
    }

    fn write(&self, below: &str, text: &str) -> PathBuf {
        let path = self.path(below);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    fn program(&self, below: &str, text: &str) -> PathBuf {
        let path = self.write(below, text);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn profile(&self, name: &str, content: Value) {
        self.write(
            &format!(".config/nono/profiles/{name}.json"),
            &content.to_string(),
        );
    }

    fn access(&self) -> AccessRules {
        AccessRules {
            directory: self.path("work"),
            write: vec![self.path("state"), self.path("not-there")],
            read: vec![self.path("bin")],
            sockets: vec![self.path("daemon.sock")],
            approval_socket: Some(self.path("approval.sock")),
            denied: vec![self.path("keys"), self.path("data/*/principal.key")],
            not_written: vec![self.path("config")],
        }
    }

    fn find(&self, config: NonoConfig, profile: &str) -> Result<Nono, NonoError> {
        Nono::find(&self.machine, config, &named(profile))
    }

    fn confine(
        &self,
        config: NonoConfig,
        profile: &str,
        environment: &[(&str, &str)],
    ) -> Result<Run, NonoError> {
        let file = self.path("run/profile.json");
        let confined = self.find(config, profile)?.confine(
            Isolation::Shared,
            &self.access(),
            &file,
            &|name| {
                environment
                    .iter()
                    .find(|(set, _)| *set == name)
                    .map(|(_, value)| value.to_string())
            },
        )?;
        let profile = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        Ok(Run { profile, confined })
    }

    /// With `profile` as the only thing the principal says.
    fn with(&self, profile: Value) -> Result<Run, NonoError> {
        self.profile("mine", profile);
        self.confine(NonoConfig::default(), "mine", &[])
    }

    fn login_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.path(".local/state/wf-logins"))
            .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
            .unwrap_or_default()
    }
}

struct Run {
    profile: Value,
    confined: Confined,
}

impl Run {
    fn at(&self, pointer: &str) -> &Value {
        self.profile.pointer(pointer).unwrap_or(&Value::Null)
    }

    fn list(&self, pointer: &str) -> Vec<Value> {
        self.at(pointer).as_array().cloned().unwrap_or_default()
    }

    fn has(&self, pointer: &str, entry: impl Into<Value>) -> bool {
        self.list(pointer).contains(&entry.into())
    }

    fn variables(&self) -> BTreeMap<&str, &Variable> {
        self.confined
            .variables
            .iter()
            .map(|(name, variable)| (name.as_str(), variable))
            .collect()
    }
}

fn named(name: &str) -> ChosenProfile {
    ChosenProfile::Named {
        name: ProfileName::try_from(name.to_string()).unwrap(),
        by: "sandbox.profiles.default".to_string(),
    }
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn refusal(result: Result<Run, NonoError>) -> String {
    match result {
        Ok(run) => panic!("not refused: {:#}", run.profile),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_process_gets_what_it_needs_and_not_what_is_denied() {
    let home = Home::new();
    let run = home.confine(NonoConfig::default(), "default", &[]).unwrap();
    for (key, path) in [
        ("allow", "work"),
        ("allow", "state"),
        ("read", "bin"),
        ("unix_socket", "daemon.sock"),
        ("deny", "keys"),
        ("deny", ".local/state/wf-logins"),
    ] {
        let list = format!("/filesystem/{key}");
        assert!(run.has(&list, shown(&home.path(path))), "{key} {path}");
    }
    assert!(!run.has("/filesystem/allow", shown(&home.path("not-there"))));
    assert_eq!(run.at("/extends"), &Value::Null);
    assert_eq!(
        run.at("/network/approval_backends/wf/url"),
        &json!(format!("unix://{}", shown(&home.path("approval.sock"))))
    );
    let words = &run.confined.words;
    assert_eq!(words[0], shown(&home.path("bin/nono")));
    assert_eq!(words[1], "run");
    assert_eq!(words.last().unwrap(), "--");
}

#[test]
fn a_profile_adds_to_what_wf_allows() {
    let home = Home::new();
    std::fs::create_dir_all(home.path(".config/nono/profiles")).unwrap();
    home.write(
        ".config/nono/profiles/base.jsonc",
        "{\n  // What all of them read.\n  \"filesystem\": {\"read\": [\"~/notes\"]},\n}\n",
    );
    let run = home
        .with(json!({
            "$schema": "https://nono.sh/schema.json",
            "meta": {"name": "mine", "version": "1"},
            "extends": ["base", "default"],
            "groups": {"include": ["user_caches_macos"]},
            "filesystem": {
                "write": [{"path": "$HOME/cache", "when": "macos"}],
            },
            "network": {
                "allow_domain": [
                    "example.com",
                    {"domain": "github.com", "endpoints": [{"method": "GET", "path": "/**"}]},
                ],
                "deny_domain": ["gitlab.com"],
                "listen_port": [3000],
            },
        }))
        .unwrap();
    assert!(run.has("/filesystem/read", shown(&home.path("notes"))));
    assert!(run.has(
        "/filesystem/write",
        json!({"path": shown(&home.path("cache")), "when": "macos"})
    ));
    assert!(run.has("/groups/include", "user_caches_macos"));
    assert!(run.has("/groups/include", "rust_runtime"));
    assert!(run.has("/network/allow_domain", "example.com"));
    assert!(run.has("/network/allow_domain", "crates.io"));
    // Only what the principal allows of it, not the whole of it too.
    assert!(!run.has("/network/allow_domain", "github.com"));
    assert!(run.has("/network/deny_domain", "gitlab.com"));
    assert_eq!(run.at("/network/listen_port"), &json!([3000]));
}

#[test]
fn a_profile_cannot_open_what_wf_denies() {
    let home = Home::new();
    std::os::unix::fs::symlink(home.path("config"), home.path("link")).unwrap();
    for (key, path) in [
        ("allow", "~/config"),
        ("allow", "~"),
        ("write", "$HOME/config/file"),
        ("write_file", "~/config/file"),
        ("allow", "~/link"),
        ("allow", "~/conf*"),
        ("allow", "$NONO_CONFIG/profiles"),
        ("write_file", "~/bin/nono"),
        // What is denied: whoever can move `keys` reads it where it is not.
        ("allow", "~/keys"),
        ("write", "~/data/w1"),
        ("unix_socket_dir_bind", "~/config"),
        // nono lets agents write the directory of a socket that is not there yet.
        ("unix_socket_bind", "~/new.sock"),
        ("bypass_protection", "~/keys"),
        ("bypass_protection", "~/keys/device"),
        ("bypass_protection", "~/.local/state/wf-logins"),
    ] {
        let mut filesystem = serde_json::Map::new();
        filesystem.insert(key.to_string(), json!([{"path": path, "when": "linux"}]));
        let said = refusal(home.with(json!({"filesystem": filesystem})));
        assert!(said.contains("mine.json"), "{said}");
        assert!(said.contains(&format!("filesystem.{key}")), "{said}");
        assert!(said.contains(path), "{said}");
    }
}

#[test]
fn a_profile_may_open_what_is_next_to_what_wf_denies() {
    let home = Home::new();
    home.with(json!({"filesystem": {
        "allow": ["$WORKDIR/target", "~/data/w1/cache", "~/keys-of-others"],
        "read": ["~"],
        "bypass_protection": ["~/.zshrc"],
    }}))
    .unwrap();
}

#[test]
fn a_path_that_cannot_be_compared_is_refused() {
    let home = Home::new();
    for path in ["$HOME/work/../config", "notes", "$ELSEWHERE/x"] {
        let said = refusal(home.with(json!({"filesystem": {"allow": [path]}})));
        assert!(
            said.contains(path) && said.contains("absolute path"),
            "{said}"
        );
    }
}

#[test]
fn a_key_that_wf_does_not_take_is_refused_by_its_name() {
    let home = Home::new();
    for (key, profile) in [
        ("platform_overrides", json!({"platform_overrides": {}})),
        ("linux", json!({"linux": {"sandbox_policy": "x"}})),
        (
            "unsafe_macos_seatbelt_rules",
            json!({"unsafe_macos_seatbelt_rules": []}),
        ),
        ("command_policies", json!({"command_policies": {}})),
        ("block", json!({"network": {"block": false}})),
        ("denny", json!({"filesystem": {"denny": []}})),
        (
            "new_key",
            json!({"network": {"custom_credentials":
                {"x": {"upstream": "https://example.com", "new_key": 1}}}}),
        ),
    ] {
        let said = refusal(home.with(profile));
        assert!(said.contains("mine.json") && said.contains(key), "{said}");
    }
}

#[test]
fn a_mistake_in_a_profile_is_told_with_its_place() {
    let home = Home::new();
    let file = home.write(
        ".config/nono/profiles/mine.json",
        "{\n  \"groups\": {,}\n}\n",
    );
    let said = home
        .find(NonoConfig::default(), "mine")
        .unwrap_err()
        .to_string();
    assert!(
        said.contains(&shown(&file)) && said.contains("line 2"),
        "{said}"
    );

    home.profile("mine", json!({"network": {"listen_port": ["http"]}}));
    let said = home
        .find(NonoConfig::default(), "mine")
        .unwrap_err()
        .to_string();
    assert!(said.contains("network.listen_port[0]"), "{said}");
}

#[test]
fn a_profile_that_is_not_there_is_told_with_what_names_it() {
    let home = Home::new();
    let said = home
        .find(NonoConfig::default(), "games")
        .unwrap_err()
        .to_string();
    assert!(
        said.contains("`games`") && said.contains("sandbox.profiles.default"),
        "{said}"
    );

    home.profile("games", json!({"extends": "missing"}));
    let said = home
        .find(NonoConfig::default(), "games")
        .unwrap_err()
        .to_string();
    assert!(
        said.contains("games.json: extends") && said.contains("`missing`"),
        "{said}"
    );

    home.profile("games", json!({"extends": "always-further/claude"}));
    let said = home
        .find(NonoConfig::default(), "games")
        .unwrap_err()
        .to_string();
    assert!(said.contains("your own profiles"), "{said}");

    home.profile("games", json!({"extends": "more"}));
    home.profile("more", json!({"extends": "games"}));
    let said = home
        .find(NonoConfig::default(), "games")
        .unwrap_err()
        .to_string();
    assert!(said.contains("circle"), "{said}");
}

#[test]
fn a_profile_named_default_of_the_principals_counts_and_extends_that_of_nono() {
    let home = Home::new();
    home.profile(
        "default",
        json!({"extends": "default", "network": {"allow_domain": ["example.com"]}}),
    );
    let nono = Nono::find(
        &home.machine,
        NonoConfig::default(),
        &ChosenProfile::Default,
    )
    .unwrap();
    let file = home.path("run.json");
    let _confined = nono
        .confine(Isolation::Shared, &home.access(), &file, &|_| None)
        .unwrap();
    assert!(
        std::fs::read_to_string(file)
            .unwrap()
            .contains("example.com")
    );
}

#[test]
fn a_login_is_neither_in_the_environment_nor_in_the_profile() {
    let home = Home::new();
    let run = home
        .confine(
            NonoConfig::default(),
            "default",
            &[
                ("ANTHROPIC_API_KEY", "the-key"),
                ("CLAUDE_CODE_OAUTH_TOKEN", "the-token"),
                ("OPENAI_API_KEY", ""),
            ],
        )
        .unwrap();
    let text = run.profile.to_string();
    assert!(
        !text.contains("the-key") && !text.contains("the-token"),
        "{text}"
    );
    let variables = run.variables();
    assert_eq!(variables["ANTHROPIC_API_KEY"], &Variable::Removed);
    // One login for each host: the harness still finds the variable of the other.
    assert_eq!(
        variables["CLAUDE_CODE_OAUTH_TOKEN"],
        &Variable::Set("placeholder".to_string())
    );
    assert!(!variables.contains_key("OPENAI_API_KEY"));

    assert_eq!(
        run.at("/network/credentials"),
        &json!(["anthropic_api_key"])
    );
    let key = run
        .at("/network/custom_credentials/anthropic_api_key/credential_key")
        .as_str()
        .unwrap();
    let file = Path::new(key.strip_prefix("file://").unwrap());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "the-key");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
}

#[test]
fn login_files_go_before_the_agent_starts_and_then_the_hook_of_the_principal_runs() {
    let home = Home::new();
    let ran = home.path("ran");
    let hook = home.program(
        "it's mine/hook",
        &format!("#!/bin/sh\necho ran >'{}'\n", ran.display()),
    );
    home.profile(
        "mine",
        json!({"session_hooks": {"before": {"script": hook, "timeout_secs": 7}}}),
    );
    // Its search path has no `rm`, as in a sandbox that hides it.
    let run = home
        .confine(
            NonoConfig::default(),
            "mine",
            &[("OPENAI_API_KEY", "the-key")],
        )
        .unwrap();
    assert_eq!(run.at("/session_hooks/before/timeout_secs"), &json!(7));
    assert!(!home.login_files().is_empty());
    let before = run.at("/session_hooks/before/script").as_str().unwrap();
    assert!(Command::new(before).status().unwrap().success());
    assert_eq!(home.login_files(), Vec::<PathBuf>::new());
    assert!(ran.exists());
}

#[test]
fn login_files_go_with_the_run_and_with_the_next_one_after_a_crash() {
    let home = Home::new();
    let mut ended = Command::new("true").spawn().unwrap();
    ended.wait().unwrap();
    let left = home.write(
        &format!(".local/state/wf-logins/{}.0.OPENAI_API_KEY", ended.id()),
        "the-key",
    );
    let login = [("OPENAI_API_KEY", "the-key")];
    let first = home
        .confine(NonoConfig::default(), "default", &login)
        .unwrap();
    assert!(!left.exists());
    let files = home.login_files();
    let second = home
        .confine(NonoConfig::default(), "default", &login)
        .unwrap();
    assert!(
        files.iter().all(|file| file.exists()),
        "of a run that goes on"
    );
    drop(first);
    assert!(files.iter().all(|file| !file.exists()));
    drop(second);
    assert_eq!(home.login_files(), Vec::<PathBuf>::new());
}

#[test]
fn without_the_login_proxy_logins_stay_where_they_are() {
    let home = Home::new();
    let config = NonoConfig {
        login_proxy: false,
        ..NonoConfig::default()
    };
    let run = home
        .confine(config, "default", &[("OPENAI_API_KEY", "the-key")])
        .unwrap();
    assert!(!run.variables().contains_key("OPENAI_API_KEY"));
    assert_eq!(run.at("/network/credentials"), &json!([]));
    assert_eq!(run.at("/session_hooks"), &Value::Null);
}

#[test]
fn a_login_of_the_profile_is_kept_from_agents_as_those_of_wf() {
    let home = Home::new();
    home.profile(
        "mine",
        json!({"network": {"credentials": ["forge"], "custom_credentials": {
            "forge": {"upstream": "https://git.example.com", "credential_key": "env://FORGE_TOKEN"},
        }}}),
    );
    let run = home
        .confine(
            NonoConfig::default(),
            "mine",
            &[("FORGE_TOKEN", "the-token")],
        )
        .unwrap();
    assert_eq!(run.variables()["FORGE_TOKEN"], &Variable::Removed);
    assert!(!run.profile.to_string().contains("the-token"));
    let route = run.at("/network/custom_credentials/forge");
    assert_eq!(route["env_var"], "FORGE_TOKEN");
    let file = route["credential_key"].as_str().unwrap();
    let file = file.strip_prefix("file://").unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "the-token");
}

#[test]
fn a_login_wf_cannot_keep_apart_is_refused() {
    let home = Home::new();
    let said = refusal(home.with(json!({"network": {"custom_credentials": {
        "claude": {"upstream": "https://API.anthropic.com/v1", "credential_key": "env://MY_KEY"},
    }}})));
    assert!(said.contains("network.custom_credentials.claude"), "{said}");
    assert!(said.contains("api.anthropic.com"), "{said}");

    let said = refusal(home.with(json!({"network": {"credentials": ["github"]}})));
    assert!(
        said.contains("network.credentials") && said.contains("`github`"),
        "{said}"
    );
}

#[test]
fn a_hook_is_a_program_that_agents_cannot_write() {
    let home = Home::new();
    let hook = |script: &str| json!({"session_hooks": {"after": {"script": script}}});
    let said = refusal(home.with(hook("$WORKDIR/hook")));
    assert!(said.contains("session_hooks.after.script"), "{said}");

    let said = refusal(home.with(hook("~/work/hook")));
    assert!(said.contains(&shown(&home.path("work/hook"))), "{said}");

    let said = refusal(home.with(hook("$TMPDIR/hook")));
    assert!(
        said.contains(&shown(&home.path("agents-tmp/hook"))),
        "{said}"
    );

    let mut profile = hook("~/hooks/after");
    profile["filesystem"] = json!({"allow": ["~/hooks"]});
    let said = refusal(home.with(profile));
    assert!(said.contains("hooks/after"), "{said}");
}

#[test]
fn an_old_nono_is_refused_and_a_new_one_told_of() {
    let home = Home::new();
    let version = |version: &str| {
        home.program("bin/nono", &format!("#!/bin/sh\necho nono {version}\n"));
        home.find(NonoConfig::default(), "default")
            .unwrap()
            .version()
    };
    assert!(!wf_nono::is_untested(&version("0.84.0").unwrap()));
    assert!(wf_nono::is_untested(&version("0.85.1").unwrap()));
    let said = version("0.83.9").unwrap_err().to_string();
    assert!(said.contains("0.83.9") && said.contains("0.84.0"), "{said}");
    let said = version("of a kind").unwrap_err().to_string();
    assert!(said.contains("of a kind"), "{said}");

    std::fs::remove_file(home.path("bin/nono")).unwrap();
    let said = home
        .find(NonoConfig::default(), "default")
        .unwrap_err()
        .to_string();
    assert!(said.contains("https://nono.sh"), "{said}");
}

#[test]
fn a_check_counts_again_after_a_change_of_what_applies() {
    let home = Home::new();
    let key = |config: NonoConfig| {
        let nono = home.find(config, "default").unwrap();
        let version = nono.version().unwrap();
        nono.key(&version, Isolation::Shared).unwrap()
    };
    let first = key(NonoConfig::default());
    assert_eq!(first, key(NonoConfig::default()));
    let gpu = NonoConfig {
        gpu: true,
        ..NonoConfig::default()
    };
    assert_ne!(first, key(gpu));
    home.profile(
        "default",
        json!({"network": {"allow_domain": ["example.com"]}}),
    );
    let second = key(NonoConfig::default());
    assert_ne!(first, second);
    home.program("bin/nono", "#!/bin/sh\necho nono 0.85.0\n");
    assert_ne!(second, key(NonoConfig::default()));
}
