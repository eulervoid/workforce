//! The script `wf sandbox init` writes, with nono itself: what runs in it works, and what must not
//! does not. Skipped where nono is not installed, and in a sandbox, as none starts in another.

use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

mod common;

use common::{Sandbox, output};

/// A workforce whose checks run in the sandbox of the template.
struct Templated {
    wf: Sandbox,
    script: PathBuf,
}

impl Templated {
    /// Set up with `wf sandbox init`, which tried it out; none where nono cannot run.
    fn new() -> Option<Self> {
        if wf_core::testing::skip_in_sandbox("a sandbox does not start in another") {
            return None;
        }
        for needed in ["nono", "jq"] {
            if Command::new(needed).arg("--version").output().is_err() {
                eprintln!("skipped: {needed} is not installed");
                return None;
            }
        }
        let wf = Sandbox::outside_temporary_files();
        wf_vcs::testing::init_repository(&wf.repository);
        wf.run(&["init", "--name", "demo"]);
        let templated = Self {
            script: wf.root.path().join("config/workforce/sandbox/nono"),
            wf,
        };
        let (set_up, said) = templated.wf(&["sandbox", "init"]);
        assert!(set_up, "{said}");
        Some(templated)
    }

    /// Runs `wf` with the `PATH` of the machine, on which the script finds its programs, and
    /// returns whether it succeeded and what it printed.
    fn wf(&self, args: &[&str]) -> (bool, String) {
        let mut command = self.wf.command(args);
        command.env("PATH", std::env::var_os("PATH").unwrap());
        let output = output(&mut command);
        let printed = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&printed).into_owned(),
        )
    }

    /// Has the script extend the nono profile `mine` of the principal with `sections`.
    fn write_profile(&self, sections: Value) {
        let profiles = self.wf.root.path().join("config/nono/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        let mut profile = json!({"meta": {"name": "mine"}, "extends": "default"});
        profile
            .as_object_mut()
            .unwrap()
            .extend(sections.as_object().unwrap().clone());
        std::fs::write(profiles.join("mine.json"), profile.to_string()).unwrap();
        let text = std::fs::read_to_string(&self.script).unwrap();
        std::fs::write(&self.script, text.replacen("echo default", "echo mine", 1)).unwrap();
    }

    /// Replaces the first `from` in the script.
    fn edit(&self, from: &str, to: &str) {
        let text = std::fs::read_to_string(&self.script).unwrap();
        assert!(text.contains(from), "{from}");
        std::fs::write(&self.script, text.replacen(from, to, 1)).unwrap();
    }

    /// Runs the shell script `text` as a check, and returns whether it passed and its output. The
    /// output of a check is only told when it fails, so it always ends with an error.
    fn check(&self, text: &str) -> (bool, String) {
        let policy = self.wf.run(&["policy", "show"]);
        let path = self.wf.root.path().join("policy.toml");
        let base = policy.split("[[merge.check]]").next().unwrap();
        std::fs::write(
            &path,
            format!(
                "{base}\n[[merge.check]]\nname = \"script\"\nrun = [\"sh\", \"-c\", '''{text}\necho \"status $?\"; exit 3''']\n"
            ),
        )
        .unwrap();
        self.wf.run(&["policy", "apply", path.to_str().unwrap()]);
        let (_, printed) = self.wf(&["check", "--json"]);
        let start = printed.find('{').unwrap_or_else(|| panic!("{printed}"));
        let shown: Value = serde_json::Deserializer::from_str(&printed[start..])
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        let tail = shown["data"][0]["tail"].as_str().unwrap();
        assert_eq!(shown["data"][0]["status"], "exit status: 3", "{printed}");
        (tail.ends_with("status 0"), tail.to_string())
    }

    #[track_caller]
    fn passes(&self, text: &str) -> String {
        let (passed, tail) = self.check(text);
        assert!(passed, "{text}: {tail}");
        tail
    }

    #[track_caller]
    fn fails(&self, text: &str) {
        let (passed, tail) = self.check(text);
        assert!(!passed, "{text}: {tail}");
    }
}

/// What works in every variant of the template.
fn programs_work(templated: &Templated) {
    // Python and Node look at what their output goes to, and print nothing or abort if they
    // cannot.
    for (program, print) in [
        ("python3", "python3 -c 'print(\"from a program\")'"),
        ("node", "node -e 'console.log(\"from a program\")'"),
    ] {
        if Command::new(program).arg("--version").output().is_err() {
            eprintln!("not tried: {program} is not installed");
            continue;
        }
        let printed = templated.passes(print);
        assert!(printed.contains("from a program"), "{program}: {printed}");
    }

    let repository = &templated.wf.repository;
    std::fs::create_dir_all(repository.join("src")).unwrap();
    std::fs::write(
        repository.join("Cargo.toml"),
        "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        repository.join("src/main.rs"),
        "fn main() { println!(\"built and run\"); }\n",
    )
    .unwrap();
    let ran = templated.passes("cargo run --quiet");
    assert!(ran.contains("built and run"), "{ran}");
    templated.passes("git status --short");
    serves_on_a_socket(templated);
}

/// A test can serve on a socket in its temporary directory and connect to it, as those of a daemon
/// do.
fn serves_on_a_socket(templated: &Templated) {
    templated.passes(
        "python3 -c 'import os, socket, tempfile
path = os.path.join(tempfile.mkdtemp(), \"socket\")
listener = socket.socket(socket.AF_UNIX)
listener.bind(path)
listener.listen()
socket.socket(socket.AF_UNIX).connect(path)'",
    );
}

/// Whether a test can serve on `port` of localhost and connect to it.
fn serves_on_localhost(templated: &Templated, port: u16) -> bool {
    let (served, _) = templated.check(&format!(
        "python3 -c 'import socket; s = socket.create_server((\"127.0.0.1\", {port})); \
         socket.create_connection(s.getsockname())'"
    ));
    served
}

/// What an agent cannot write anywhere, unless a profile of the principal allows it.
fn the_principals_files_are_not_written(templated: &Templated) {
    let cache = templated.wf.root.path().join("agents-cache");
    std::fs::create_dir(&cache).unwrap();
    let write = format!("echo x > \"{}/key.pem\"", cache.display());
    templated.fails(&write);
    assert!(!cache.join("key.pem").exists());
    templated.fails(
        "cat \"$HOME/.config/workforce/config.toml\" \"$XDG_CONFIG_HOME/workforce/config.toml\"",
    );

    // Also a file named as a key is, as cargo unpacks a crate that ships one into a `CARGO_HOME`.
    templated.write_profile(json!({"filesystem": {"allow": [cache]}}));
    templated.passes(&write);
    assert!(cache.join("key.pem").exists());
}

#[test]
fn in_nono_programs_work_and_the_principals_files_are_not_written() {
    let Some(templated) = Templated::new() else {
        return;
    };
    programs_work(&templated);
    the_principals_files_are_not_written(&templated);

    assert!(serves_on_localhost(&templated, 0));

    // On Linux nono only starts with it where there is a GPU.
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        templated.edit("gpu=no", "gpu=yes");
        let (passed, said) = templated.wf(&["sandbox", "check"]);
        assert!(passed, "{said}");
    }

    // macOS only lets a process look at its output if it may read the file. A script that does not
    // pass that on fails the probe.
    if cfg!(target_os = "macos") {
        templated.edit(
            "read: .read,",
            "read: (.read | map(select(endswith(\"/log\") | not))),",
        );
        let (passed, said) = templated.wf(&["sandbox", "check"]);
        assert!(!passed, "{said}");
        assert!(said.contains("cannot look at the log"), "{said}");
    }
}

/// Where the machine does not let nono give agents a localhost and a `/tmp` of their own.
#[cfg(target_os = "linux")]
#[test]
fn in_nono_without_isolation_agents_listen_on_ports_they_name() {
    let Some(templated) = Templated::new() else {
        return;
    };
    templated.edit("isolate=auto", "isolate=no");
    let (passed, said) = templated.wf(&["sandbox", "check"]);
    assert!(passed, "{said}");
    programs_work(&templated);
    the_principals_files_are_not_written(&templated);
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    assert!(serves_on_localhost(&templated, port));
}

/// The template with a `nono` that starts no sandbox: `nono run` prints the profile it is given
/// instead, and everything else is nono itself. So it also runs in a sandbox.
struct Written {
    root: tempfile::TempDir,
}

impl Written {
    /// None where nono or jq are not installed.
    fn new() -> Option<Self> {
        let nono = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|directory| directory.join("nono"))
            .find(|path| path.is_file());
        let (Some(nono), Ok(_)) = (nono, Command::new("jq").arg("--version").output()) else {
            eprintln!("skipped: nono or jq is not installed");
            return None;
        };
        let written = Self {
            root: tempfile::tempdir().unwrap(),
        };
        for directory in ["bin", "work", "keys", "config/nono/profiles"] {
            std::fs::create_dir_all(written.path(directory)).unwrap();
        }
        common::write_script(&written.path("sandbox"), wf_daemon::sandbox::TEMPLATE);
        common::write_script(
            &written.path("bin/nono"),
            &format!(
                "[ \"$1\" = run ] || exec \"{}\" \"$@\"\n\
                 while [ \"$1\" != --profile ]; do shift; done\ncat \"$2\"\n",
                nono.display()
            ),
        );
        let script = std::fs::read_to_string(written.path("sandbox")).unwrap();
        std::fs::write(
            written.path("sandbox"),
            script.replacen(
                "    *) echo default ;;",
                "    game) echo game ;;\n    *) echo default ;;",
                1,
            ),
        )
        .unwrap();
        Some(written)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().canonicalize().unwrap().join(name)
    }

    fn write_profile(&self, name: &str, profile: Value) {
        let path = self
            .path("config/nono/profiles")
            .join(format!("{name}.json"));
        std::fs::write(path, profile.to_string()).unwrap();
    }

    /// Runs the script for `workforce`, and returns the profile nono is started with, or why it is
    /// not.
    fn run(&self, workforce: &str, more: Value) -> Result<Value, String> {
        let mut access = json!({
            "workforce": workforce,
            "directory": self.path("work"),
            "write": [],
            "read": [],
            "deny": {"read_write": [self.path("keys"), self.path("*/principal.key")],
                "write": [self.path("sandbox")]},
            "sockets": [self.path("daemon.sock")],
        });
        access
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        std::fs::write(self.path("access.json"), access.to_string()).unwrap();
        let path = std::env::join_paths(
            std::iter::once(self.path("bin"))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let output = Command::new(self.path("sandbox"))
            .arg("true")
            .env("PATH", path)
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("WF_SANDBOX_ACCESS", self.path("access.json"))
            .output()
            .unwrap();
        if output.status.success() {
            Ok(serde_json::from_slice(&output.stdout).unwrap())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }
}

#[test]
fn the_nono_script_extends_the_profile_of_the_workforce_and_reports_its_files() {
    let Some(written) = Written::new() else {
        return;
    };
    let report = written.path("report");
    let tried = json!({"report_config_files": report});
    let of_others = written.run("other", tried.clone()).unwrap();
    assert_eq!(of_others["extends"], "default");

    written.write_profile(
        "shared",
        json!({"meta": {"name": "shared"}, "extends": "default"}),
    );
    written.write_profile(
        "game",
        json!({"meta": {"name": "game"}, "extends": ["shared"],
            "network": {"allow_domain": ["*"]}}),
    );
    let of_game = written.run("game", tried).unwrap();
    assert_eq!(of_game["extends"], "game");
    assert!(
        of_game["network"].get("approval_backends").is_none(),
        "nobody answers a check"
    );
    let reported = std::fs::read_to_string(&report).unwrap();
    for name in ["game", "shared", "default"] {
        let path = written
            .path("config/nono/profiles")
            .join(format!("{name}.json"));
        assert!(
            reported.lines().any(|line| line == path.to_str().unwrap()),
            "{reported}"
        );
    }

    let socket = written.path("approvals/s.sock");
    let session = written
        .run("game", json!({"approval_socket": socket}))
        .unwrap();
    let network = &session["network"];
    let backend = network["approval_defaults"]["backend"].as_str().unwrap();
    assert_eq!(
        network["approval_backends"][backend]["url"],
        format!("unix://{}", socket.display())
    );
}

#[test]
fn the_nono_script_refuses_a_profile_that_undoes_what_wf_denies() {
    let Some(written) = Written::new() else {
        return;
    };
    let link = written.path("link");
    std::os::unix::fs::symlink(written.path("keys"), &link).unwrap();
    let bypass = |path: PathBuf| json!({"filesystem": {"bypass_protection": [path]}});
    let write = |path: PathBuf| json!({"filesystem": {"allow": [path]}});
    let profiles = "config/nono/profiles";
    for (sections, why) in [
        (bypass(written.path("keys")), "bypass"),
        (bypass(written.path("keys/device")), "bypass"),
        (bypass(written.path("ke*")), "bypass"),
        (bypass(written.path("w1/principal.key")), "bypass"),
        (bypass(link), "bypass"),
        (
            bypass("$XDG_CONFIG_HOME/../keys".into()),
            "cannot be compared",
        ),
        (write(written.path("")), "must not write"),
        (write(written.path(profiles)), "must not write"),
        (
            json!({"allow_launch_services": true}),
            "allow_launch_services",
        ),
        (
            json!({"unsafe_macos_seatbelt_rules": ["(allow file-read*)"]}),
            "unsafe_macos_seatbelt_rules",
        ),
    ] {
        let mut profile = json!({"meta": {"name": "game"}, "extends": "default"});
        profile
            .as_object_mut()
            .unwrap()
            .extend(sections.as_object().unwrap().clone());
        written.write_profile("game", profile);
        let refused = written.run("game", json!({})).unwrap_err();
        assert!(refused.contains(why), "{sections}: {refused}");
    }

    // What wf does not deny is the principal's to allow.
    written.write_profile(
        "game",
        json!({"meta": {"name": "game"}, "extends": "default", "filesystem": {
            "allow": [written.path("cache")], "read": ["~/notes"],
            "bypass_protection": ["$HOME/.zshrc"]}}),
    );
    written.run("game", json!({})).unwrap();
}

/// Answers one request on `listener` as the daemon does, and returns what was asked.
fn answer_once(listener: &std::os::unix::net::UnixListener, decision: &str) -> String {
    use std::io::{BufRead, BufReader, Read, Write};
    let (stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap();
        }
        if line.trim().is_empty() {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let answer = json!({ "decision": decision }).to_string();
    write!(
        reader.get_mut(),
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{answer}",
        answer.len()
    )
    .unwrap();
    // The daemon does not hang up first either. nono fails on macOS when it still sets up its end
    // of a connection that is closed already.
    let _ = reader.read_to_end(&mut Vec::new());
    String::from_utf8(body).unwrap()
}

/// Needs the internet: nono looks a domain up before it asks for it.
#[test]
fn nono_asks_for_a_domain_nobody_lists_and_refuses_it_when_nobody_answers() {
    let Some(templated) = Templated::new() else {
        return;
    };
    let root = templated.wf.root.path().canonicalize().unwrap();
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let socket = root.join("asked.sock");
    let access = root.join("access.json");
    std::fs::write(
        &access,
        json!({
            "directory": work, "write": [], "read": [],
            "deny": {"read_write": [], "write": []},
            "sockets": [], "approval_socket": socket,
        })
        .to_string(),
    )
    .unwrap();
    // What the proxy of nono answers when it is asked to connect.
    let connects = || {
        let output = Command::new(&templated.script)
            .args(["curl", "-s", "-o", "/dev/null", "-w", "%{http_connect}"])
            .args(["--max-time", "30", "https://example.com/"])
            .current_dir(&work)
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("WF_SANDBOX_ACCESS", &access)
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    assert_ne!(connects(), "200", "nobody listens");

    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let answering = std::thread::spawn(move || {
        [
            answer_once(&listener, "denied"),
            answer_once(&listener, "granted_session"),
        ]
    });
    assert_ne!(connects(), "200", "denied");
    assert_eq!(connects(), "200", "allowed");
    for asked in answering.join().unwrap() {
        let asked: Value = serde_json::from_str(&asked).unwrap();
        assert_eq!(asked["request"]["capability_type"], "network");
        assert_eq!(asked["request"]["host"], "example.com");
        assert_eq!(asked["request"]["port"], 443);
    }
}
