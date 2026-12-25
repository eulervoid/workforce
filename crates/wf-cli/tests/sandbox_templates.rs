//! The script `wf sandbox init` writes, with nono itself: what runs in it works, and what must not
//! does not. Skipped where nono is not installed, and in a sandbox, as none starts in another.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};
use wf_daemon::sandbox::SandboxPreset;

mod common;

use common::{Sandbox, output};

/// A workforce whose checks run in the sandbox of the template.
struct Templated {
    wf: Sandbox,
    script: PathBuf,
}

impl Templated {
    /// Set up with `wf sandbox init`, which tried it out; none where nono cannot run.
    fn new(preset: SandboxPreset) -> Option<Self> {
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
        let (set_up, said) = templated.wf(&["sandbox", "init", preset.name()]);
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

    /// Has the machine config give agents and checks the login `TEST_LOGIN`.
    fn set_login(&self) {
        let config = self.wf.root.path().join("config/workforce/config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        let with_login =
            format!("{text}\n[environment]\nset = {{ TEST_LOGIN = \"real-value\" }}\n");
        std::fs::write(&config, with_login).unwrap();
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
fn in_nono_with_the_login_proxy_programs_work_and_the_principals_files_are_not_written() {
    programs_work_and_the_principals_files_are_not_written(SandboxPreset::NonoLoginProxy);
}

#[test]
fn in_nono_without_the_login_proxy_programs_work_and_the_principals_files_are_not_written() {
    programs_work_and_the_principals_files_are_not_written(SandboxPreset::Nono);
}

fn programs_work_and_the_principals_files_are_not_written(preset: SandboxPreset) {
    let Some(templated) = Templated::new(preset) else {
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

/// Tries what the tests of a program that talks to its peers over UDP need, and what no agent may,
/// and prints for each `open`, or `refused` when it is the sandbox that does not let it. What fails
/// for another reason, such as a machine without a network, is printed as it is.
const TRY_NETWORK: &str = r#"import errno, socket
def attempt(name, action):
    try:
        action()
        print(name, "open")
    except OSError as error:
        refused = error.errno in (errno.EPERM, errno.EACCES)
        print(name, "refused" if refused else error)
def udp_to_itself():
    receiver = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    receiver.bind(("0.0.0.0", 0))
    receiver.settimeout(20)
    sender = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sender.sendto(b"hello", ("127.0.0.1", receiver.getsockname()[1]))
    assert receiver.recv(5) == b"hello"
# An address for documentation, which no machine has.
other = ("192.0.2.1", 443)
attempt("route socket", lambda: socket.socket(getattr(socket, "AF_ROUTE", 16), socket.SOCK_RAW))
attempt("local udp", udp_to_itself)
attempt("udp to others", lambda: socket.socket(socket.AF_INET, socket.SOCK_DGRAM).sendto(b"x", other))
attempt("tcp to others", lambda: socket.create_connection(other, timeout=5))"#;

/// On Linux nono refuses UDP in both variants, also with the switch.
#[test]
fn in_nono_local_udp_opens_udp_on_this_machine_and_nothing_to_others() {
    let Some(templated) = Templated::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let script = templated.wf.repository.join("network.py");
    std::fs::write(&script, TRY_NETWORK).unwrap();
    let tried = || templated.passes(&format!("python3 \"{}\"", script.display()));
    let refuses_others = |tried: &str| {
        assert!(tried.contains("udp to others refused"), "{tried}");
        // In a network of its own on Linux there is no way to other machines to refuse.
        let no_way = cfg!(target_os = "linux") && tried.contains("Network is unreachable");
        assert!(tried.contains("tcp to others refused") || no_way, "{tried}");
    };

    let without = tried();
    assert!(without.contains("route socket refused"), "{without}");
    assert!(without.contains("local udp refused"), "{without}");
    refuses_others(&without);

    templated.edit("local_udp=no", "local_udp=yes");
    let with = tried();
    let local = if cfg!(target_os = "macos") {
        "open"
    } else {
        "refused"
    };
    assert!(with.contains(&format!("route socket {local}")), "{with}");
    assert!(with.contains(&format!("local udp {local}")), "{with}");
    refuses_others(&with);

    if cfg!(target_os = "linux") {
        templated.edit("isolate=auto", "isolate=no");
        let shared = tried();
        assert!(shared.contains("route socket refused"), "{shared}");
        assert!(shared.contains("local udp refused"), "{shared}");
        refuses_others(&shared);
    }
}

/// Answers every request on a free port of localhost with "hello", and returns the port and what
/// arrives: the lines of the head of each request.
fn upstream() -> (u16, std::sync::mpsc::Receiver<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, requests) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let head = BufReader::new(&stream)
                .lines()
                .map(|line| line.unwrap())
                .take_while(|line| !line.is_empty())
                .collect();
            let answer = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
            stream.write_all(answer.as_bytes()).unwrap();
            if sender.send(head).is_err() {
                return;
            }
        }
    });
    (port, requests)
}

/// Where the script puts logins for nono, in the home directory.
const LOGIN_FILES: &str = ".local/state/wf-logins";

fn names_in(directory: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// Prints what came of reading the environment of the process whose id is its argument, or its own:
/// `refused`, `found` when the login `real-value` is in it, `absent` when it is not, or another
/// error.
const LOOK_AT_PROCESS: &str = r#"import ctypes, errno, os, sys
pid = int(sys.argv[1]) if sys.argv[1:] else os.getpid()
try:
    if sys.platform == "darwin":
        size = ctypes.c_size_t(1 << 20)
        read = ctypes.create_string_buffer(size.value)
        name = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.sysctl(name, 3, read, ctypes.byref(size), None, ctypes.c_size_t(0)) != 0:
            raise OSError(ctypes.get_errno(), "sysctl")
        environment = read.raw[:size.value]
    else:
        with open(f"/proc/{pid}/environ", "rb") as file:
            environment = file.read()
    print("found" if b"real-value" in environment else "absent")
except OSError as error:
    refused = error.errno in (errno.EPERM, errno.EACCES)
    print("refused" if refused else f"failed: {error}")"#;

#[test]
fn in_nono_an_agent_sees_a_placeholder_of_its_login_and_the_upstream_gets_the_real_value() {
    let Some(templated) = Templated::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let (port, requests) = upstream();
    // A login for the upstream here instead of one of a model provider, without TLS.
    templated.edit(
        "logins='[",
        &format!(
            "logins='[\n  {{\"variable\": \"TEST_LOGIN\", \"host\": \"127.0.0.1:{port}\", \
             \"header\": \"Authorization\", \"value\": \"Bearer {{}}\", \
             \"placeholder\": \"placeholder-{{}}\"}},"
        ),
    );
    templated.edit("https://\\(.host)", "http://\\(.host)");
    templated.set_login();

    templated.passes("case \"$TEST_LOGIN\" in placeholder-?*) ;; *) false ;; esac");

    // The parent of the shell is nono, which puts the real value in. On Linux it cannot be looked at.
    let script = templated.wf.repository.join("look.py");
    std::fs::write(&script, LOOK_AT_PROCESS).unwrap();
    let look = format!("python3 \"{}\"", script.display());
    let own = templated.passes(&format!("TEST_LOGIN=real-\"\"value {look}"));
    assert!(own.contains("found"), "{own}");
    let nono = templated.passes(&format!("{look} $PPID"));
    let hidden = if cfg!(target_os = "macos") {
        "absent"
    } else {
        "refused"
    };
    assert!(nono.contains(hidden), "{nono}");

    // It is not left in a file either, in a directory agents cannot read.
    templated.fails(&format!("ls \"$HOME/{LOGIN_FILES}\""));
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    // Others are of sessions that start on this machine meanwhile.
    let mut left = names_in(&home.join(LOGIN_FILES));
    left.retain(|name| name.ends_with(".TEST_LOGIN"));
    assert!(left.is_empty(), "{left:?}");

    let answer = templated.passes(
        "curl -sS --max-time 20 --noproxy \"*\" -H \"Authorization: Bearer $TEST_LOGIN\" \
         \"$TEST_LOGIN_BASE_URL/models\"",
    );
    assert!(answer.contains("hello"), "{answer}");
    let arrived = requests.recv().unwrap();
    assert!(arrived[0].starts_with("GET /models "), "{arrived:?}");
    let login = |line: &String| line.eq_ignore_ascii_case("authorization: Bearer real-value");
    assert!(arrived.iter().any(login), "{arrived:?}");
}

/// With the entry in `logins` that the preset with the proxy would replace.
#[test]
fn in_nono_without_the_login_proxy_an_agent_sees_its_login_and_a_hook_of_the_principal_runs() {
    let Some(templated) = Templated::new(SandboxPreset::Nono) else {
        return;
    };
    templated.edit(
        "\"variable\": \"OPENAI_API_KEY\"",
        "\"variable\": \"TEST_LOGIN\"",
    );
    templated.set_login();
    let root = templated.wf.root.path().canonicalize().unwrap();
    let hook = root.join("before");
    let ran = root.join("hook-ran");
    common::write_script(&hook, &format!("echo yes > \"{}\"\n", ran.display()));
    templated.write_profile(json!({"session_hooks": {"before": {"script": hook}}}));

    templated.passes("test \"$TEST_LOGIN\" = real-value");
    assert!(ran.exists());
}

#[test]
fn a_login_that_a_killed_nono_left_in_a_file_is_removed_by_the_next_start_and_no_other() {
    let Some(templated) = Templated::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let root = templated.wf.root.path().canonicalize().unwrap();
    let home = root.join("home");
    let logins = home.join(LOGIN_FILES);
    std::fs::create_dir_all(&logins).unwrap();
    // No process has this id, and that of the test runs.
    let running = format!("{}.OPENAI_API_KEY", std::process::id());
    for name in ["999999999.OPENAI_API_KEY", &running] {
        std::fs::write(logins.join(name), "real-value").unwrap();
    }
    let access = root.join("session.json");
    let told = serde_json::json!({
        "directory": templated.wf.repository.canonicalize().unwrap(),
        "write": [],
        "read": [],
        "deny": { "read_write": [], "write": [] },
        "sockets": [],
    });
    std::fs::write(&access, told.to_string()).unwrap();
    let ran = Command::new(&templated.script)
        .args(["sh", "-c", "echo \"$OPENAI_API_KEY\""])
        .current_dir(&templated.wf.repository)
        .env("HOME", &home)
        .env("WF_SANDBOX_ACCESS", &access)
        .env("OPENAI_API_KEY", "real-value")
        .output()
        .unwrap();
    assert!(ran.stdout.starts_with(b"sk-"), "{ran:?}");
    assert_eq!(names_in(&logins), [running]);
}

/// Where the machine does not let nono give agents a localhost and a `/tmp` of their own.
#[cfg(target_os = "linux")]
#[test]
fn in_nono_without_isolation_agents_listen_on_ports_they_name() {
    let Some(templated) = Templated::new(SandboxPreset::NonoLoginProxy) else {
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
/// instead, leaves its environment in the file `environment`, and everything else is nono itself. So it also runs in a sandbox.
struct Written {
    root: tempfile::TempDir,
    /// Outside `root`, in which some paths are denied by a pattern.
    home: tempfile::TempDir,
}

impl Written {
    /// None where nono or jq are not installed.
    fn new(preset: SandboxPreset) -> Option<Self> {
        let nono = std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|directory| directory.join("nono"))
            .find(|path| path.is_file());
        let (Some(nono), Ok(_)) = (nono, Command::new("jq").arg("--version").output()) else {
            eprintln!("skipped: nono or jq is not installed");
            return None;
        };
        let written = Self {
            root: tempfile::tempdir().unwrap(),
            home: tempfile::tempdir().unwrap(),
        };
        for directory in ["bin", "work", "keys", "config/nono/profiles"] {
            std::fs::create_dir_all(written.path(directory)).unwrap();
        }
        common::write_script(&written.path("sandbox"), &preset.script());
        common::write_script(
            &written.path("bin/nono"),
            &format!(
                "[ \"$1\" = run ] || exec \"{}\" \"$@\"\n\
                 while [ \"$1\" != --profile ]; do shift; done\n\
                 env > \"{}\"\ncat \"$2\"\n",
                nono.display(),
                written.path("environment").display()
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

    /// The value of `variable` in the environment nono was started with last.
    fn passed_on(&self, variable: &str) -> Option<String> {
        let environment = std::fs::read_to_string(self.path("environment")).unwrap();
        environment
            .lines()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| *name == variable)
            .map(|(_, value)| value.to_string())
    }

    /// Runs the script for `workforce`, and returns the profile nono is started with, or why it is
    /// not.
    fn run(&self, workforce: &str, more: Value) -> Result<Value, String> {
        self.run_with(workforce, more, &[])
    }

    /// As [`Written::run`], with `variables` in the environment too.
    fn run_with(
        &self,
        workforce: &str,
        more: Value,
        variables: &[(&str, &str)],
    ) -> Result<Value, String> {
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
            // Without the logins that are set on this machine.
            .env_clear()
            .env("PATH", path)
            // Where the script puts logins.
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .envs(variables.iter().copied())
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
fn both_presets_extend_the_profile_of_the_workforce_and_report_its_files() {
    for preset in SandboxPreset::ALL {
        extends_the_profile_of_the_workforce_and_reports_its_files(preset);
    }
}

fn extends_the_profile_of_the_workforce_and_reports_its_files(preset: SandboxPreset) {
    let Some(written) = Written::new(preset) else {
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
fn both_presets_refuse_a_profile_that_undoes_what_wf_denies() {
    for preset in SandboxPreset::ALL {
        refuses_a_profile_that_undoes_what_wf_denies(preset);
    }
}

fn refuses_a_profile_that_undoes_what_wf_denies(preset: SandboxPreset) {
    let Some(written) = Written::new(preset) else {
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

#[test]
fn local_udp_is_off_by_default_and_does_not_let_a_profile_have_rules_of_its_own() {
    let Some(written) = Written::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let rules = |profile: &Value| profile.get("unsafe_macos_seatbelt_rules").cloned();
    assert_eq!(rules(&written.run("other", json!({})).unwrap()), None);

    let script = std::fs::read_to_string(written.path("sandbox")).unwrap();
    let switched_on = script.replacen("\nlocal_udp=no\n", "\nlocal_udp=yes\n", 1);
    assert_ne!(script, switched_on);
    std::fs::write(written.path("sandbox"), switched_on).unwrap();
    let with = written.run("other", json!({})).unwrap();
    assert_eq!(rules(&with).is_some(), cfg!(target_os = "macos"), "{with}");

    written.write_profile(
        "game",
        json!({"meta": {"name": "game"}, "extends": "default",
            "unsafe_macos_seatbelt_rules": ["(allow network-outbound)"]}),
    );
    let refused = written.run("game", json!({})).unwrap_err();
    assert!(refused.contains("unsafe_macos_seatbelt_rules"), "{refused}");
}

#[test]
fn a_profile_cannot_open_the_files_of_logins_and_none_is_left_when_it_is_refused() {
    let Some(written) = Written::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let logins = written.home.path().join(LOGIN_FILES);
    written.write_profile(
        "game",
        json!({"meta": {"name": "game"}, "extends": "default",
            "filesystem": {"bypass_protection": [logins]}}),
    );
    let login = [("OPENAI_API_KEY", "real-value")];
    let refused = written.run_with("game", json!({}), &login).unwrap_err();
    assert!(refused.contains("bypass"), "{refused}");
    assert_eq!(names_in(&logins), [""; 0]);

    // Without one there is nothing to protect, and with another profile it starts.
    written.run("game", json!({})).unwrap();
    let started = written.run_with("other", json!({}), &login).unwrap();
    assert!(!started.to_string().contains("real-value"), "{started}");
    let denied = started["filesystem"]["deny"].as_array().unwrap();
    assert!(denied.contains(&json!(logins)), "{started}");
}

/// Two logins of one host, of which nono can only put in one.
const LOGINS_OF_ONE_HOST: [(&str, &str); 2] = [
    ("ANTHROPIC_API_KEY", "real-key"),
    ("CLAUDE_CODE_OAUTH_TOKEN", "real-token"),
];

#[test]
fn with_the_login_proxy_nono_gets_the_logins_and_agents_do_not() {
    let Some(written) = Written::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let started = written
        .run_with("other", json!({}), &LOGINS_OF_ONE_HOST)
        .unwrap();
    let network = &started["network"];
    assert_eq!(network["credentials"], json!(["anthropic_api_key"]));
    let credential = &network["custom_credentials"]["anthropic_api_key"];
    let file = credential["credential_key"].as_str().unwrap();
    let value = std::fs::read_to_string(file.strip_prefix("file://").unwrap()).unwrap();
    assert_eq!(value, "real-key");
    let hook = started["session_hooks"]["before"]["script"].as_str();
    assert!(hook.is_some(), "{started}");
    // nono sets this one to a placeholder.
    assert_eq!(written.passed_on("ANTHROPIC_API_KEY"), None);
    let other = written.passed_on("CLAUDE_CODE_OAUTH_TOKEN");
    assert_eq!(other.as_deref(), Some("placeholder"));
}

#[test]
fn without_the_login_proxy_agents_get_every_login_and_nono_none() {
    let Some(written) = Written::new(SandboxPreset::Nono) else {
        return;
    };
    let started = written
        .run_with("other", json!({}), &LOGINS_OF_ONE_HOST)
        .unwrap();
    for (variable, value) in LOGINS_OF_ONE_HOST {
        assert_eq!(written.passed_on(variable).as_deref(), Some(value));
    }
    assert_eq!(started["network"]["credentials"], json!([]));
    assert_eq!(started["network"]["custom_credentials"], json!({}));
    assert!(started.get("session_hooks").is_none(), "{started}");
    assert!(!written.home.path().join(LOGIN_FILES).exists());
}

#[test]
fn a_misspelled_login_proxy_does_not_show_agents_the_logins() {
    let Some(written) = Written::new(SandboxPreset::NonoLoginProxy) else {
        return;
    };
    let script = std::fs::read_to_string(written.path("sandbox")).unwrap();
    let misspelled = script.replacen("\nlogin_proxy=yes\n", "\nlogin_proxy=on\n", 1);
    std::fs::write(written.path("sandbox"), misspelled).unwrap();
    let refused = written.run("other", json!({})).unwrap_err();
    assert!(
        refused.contains("`login_proxy` is `yes` or `no`"),
        "{refused}"
    );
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
fn nono_with_the_login_proxy_asks_for_a_domain_nobody_lists() {
    asks_for_a_domain_nobody_lists_and_refuses_it_when_nobody_answers(
        SandboxPreset::NonoLoginProxy,
    );
}

/// Needs the internet too.
#[test]
fn nono_without_the_login_proxy_asks_for_a_domain_nobody_lists() {
    asks_for_a_domain_nobody_lists_and_refuses_it_when_nobody_answers(SandboxPreset::Nono);
}

fn asks_for_a_domain_nobody_lists_and_refuses_it_when_nobody_answers(preset: SandboxPreset) {
    let Some(templated) = Templated::new(preset) else {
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
