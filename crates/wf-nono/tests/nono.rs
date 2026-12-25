//! With nono itself: what runs in it works, and what must not does not. Skipped where nono is not
//! installed, and in a sandbox, as none starts in another.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use wf_nono::{
    AccessRules, ChosenProfile, IsolateConfig, Isolation, Machine, Nono, NonoConfig, ProfileName,
    Variable,
};

/// A machine of its own for the profiles and logins, and an agent that works in it. Programs find
/// their files in the home directory of whoever runs the test.
struct Agent {
    /// Outside the temporary files of the system, which every sandbox lets agents write.
    _root: tempfile::TempDir,
    /// In a short path, as those of sockets are limited.
    _short: tempfile::TempDir,
    machine: Machine,
    config: NonoConfig,
    profile: ChosenProfile,
    environment: BTreeMap<&'static str, String>,
    approval_socket: Option<PathBuf>,
}

impl Agent {
    /// None where nono cannot run.
    fn new() -> Option<Self> {
        if wf_core::testing::skip_in_sandbox("a sandbox does not start in another") {
            return None;
        }
        let search_path = std::env::var_os("PATH").unwrap();
        if !std::env::split_paths(&search_path).any(|directory| directory.join("nono").is_file()) {
            eprintln!("skipped: nono is not installed");
            return None;
        }
        let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let short = tempfile::tempdir_in("/tmp").unwrap();
        let mut machine = Machine::below(&root.path().canonicalize().unwrap(), search_path);
        machine.temporary = short.path().join("agents");
        let agent = Self {
            _root: root,
            _short: short,
            machine,
            config: NonoConfig::default(),
            profile: ChosenProfile::Default,
            environment: BTreeMap::new(),
            approval_socket: None,
        };
        for directory in ["work", "keys"] {
            std::fs::create_dir(agent.path(directory)).unwrap();
        }
        std::fs::write(agent.path("keys/device.key"), "a key").unwrap();
        Some(agent)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.machine.home.join(name)
    }

    fn write_profile(&mut self, profile: Value) {
        let profiles = self.path(".config/nono/profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::write(profiles.join("mine.json"), profile.to_string()).unwrap();
        self.profile = ChosenProfile::Named {
            name: ProfileName::try_from("mine".to_string()).unwrap(),
            by: "sandbox.profiles.default".to_string(),
        };
    }

    /// Runs `program` as wf does, in the first isolation that works here.
    fn run(&self, program: &[&str]) -> Output {
        let nono = Nono::find(&self.machine, self.config, &self.profile).unwrap();
        nono.version().unwrap();
        let isolation = self
            .config
            .isolate
            .to_try()
            .iter()
            .copied()
            .find(|isolation| self.start(&nono, *isolation, &["true"]).status.success())
            .unwrap_or(Isolation::Shared);
        self.start(&nono, isolation, program)
    }

    fn start(&self, nono: &Nono, isolation: Isolation, program: &[&str]) -> Output {
        let access = AccessRules {
            directory: self.path("work"),
            approval_socket: self.approval_socket.clone(),
            denied: vec![self.path("keys")],
            not_written: vec![self.path("gitconfig")],
            ..AccessRules::default()
        };
        let confined = nono
            .confine(isolation, &access, &self.path("profile.json"), &|name| {
                self.environment.get(name).cloned()
            })
            .unwrap();
        let mut command = Command::new(&confined.words[0]);
        command
            .args(&confined.words[1..])
            .args(program)
            .current_dir(self.path("work"))
            .envs(&self.environment);
        for (name, variable) in &confined.variables {
            match variable {
                Variable::Set(value) => command.env(name, value),
                Variable::Removed => command.env_remove(name),
            };
        }
        command.output().unwrap()
    }

    /// Runs the shell script `text`, and returns whether it passed and its output.
    fn shell(&self, text: &str) -> (bool, String) {
        let output = self.run(&["sh", "-c", text]);
        let printed = [output.stdout, output.stderr].concat();
        (
            output.status.success(),
            String::from_utf8_lossy(&printed).into_owned(),
        )
    }

    #[track_caller]
    fn passes(&self, text: &str) -> String {
        let (passed, printed) = self.shell(text);
        assert!(passed, "{text}: {printed}");
        printed
    }

    #[track_caller]
    fn fails(&self, text: &str) {
        let (passed, printed) = self.shell(text);
        assert!(!passed, "{text}: {printed}");
    }
}

fn write_program(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn programs_work(agent: &Agent) {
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
        let printed = agent.passes(print);
        assert!(printed.contains("from a program"), "{program}: {printed}");
    }

    let work = agent.path("work");
    std::fs::create_dir_all(work.join("src")).unwrap();
    std::fs::write(
        work.join("Cargo.toml"),
        "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() { println!(\"built and run\"); }\n",
    )
    .unwrap();
    // Not into the directory the tests of wf are built in.
    let ran = agent.passes("env -u CARGO_TARGET_DIR cargo run --quiet");
    assert!(ran.contains("built and run"), "{ran}");
    agent.passes("git init --quiet . && git status --short");
    // A test can serve on a socket in its temporary directory and connect to it, as those of a
    // daemon do.
    agent.passes(
        "python3 -c 'import os, socket, tempfile
path = os.path.join(tempfile.mkdtemp(), \"socket\")
listener = socket.socket(socket.AF_UNIX)
listener.bind(path)
listener.listen()
socket.socket(socket.AF_UNIX).connect(path)'",
    );
}

/// Whether a test can serve on `port` of localhost and connect to it.
fn serves_on_localhost(agent: &Agent, port: u16) -> bool {
    let (served, _) = agent.shell(&format!(
        "python3 -c 'import socket; s = socket.create_server((\"127.0.0.1\", {port})); \
         socket.create_connection(s.getsockname())'"
    ));
    served
}

/// What an agent cannot reach, unless a profile of the principal allows it.
fn the_principals_files_are_out_of_reach(agent: &mut Agent) {
    let cache = agent.path("agents-cache");
    std::fs::create_dir(&cache).unwrap();
    let write = format!("echo x > \"{}/key.pem\"", cache.display());
    agent.fails(&write);
    assert!(!cache.join("key.pem").exists());
    let read_key = format!("cat \"{}\"", agent.path("keys/device.key").display());
    agent.fails(&read_key);

    // Also a file named as a key is, as cargo unpacks a crate that ships one into a `CARGO_HOME`.
    // That a profile allows to read more does not open what wf denies.
    agent.write_profile(json!({"filesystem": {"allow": [cache]}}));
    agent.passes(&write);
    assert!(cache.join("key.pem").exists());
    agent.fails(&read_key);
    if cfg!(target_os = "macos") {
        // On Linux nono refuses to start with a denied directory in one that can be read.
        let home = agent.machine.home.clone();
        agent.write_profile(json!({"filesystem": {"read": [home]}}));
        agent.fails(&read_key);
    }
}

#[test]
fn programs_work_and_the_principals_files_are_out_of_reach_with_and_without_the_login_proxy() {
    for login_proxy in [true, false] {
        let Some(mut agent) = Agent::new() else {
            return;
        };
        agent.config.login_proxy = login_proxy;
        programs_work(&agent);
        assert!(serves_on_localhost(&agent, 0));
        the_principals_files_are_out_of_reach(&mut agent);
    }
}

/// On Linux nono only starts with it where there is a GPU.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn an_agent_starts_with_the_gpu() {
    let Some(mut agent) = Agent::new() else {
        return;
    };
    agent.config.gpu = true;
    agent.passes("true");
}

/// Where the machine does not let nono give agents a localhost and a `/tmp` of their own.
#[cfg(target_os = "linux")]
#[test]
fn without_isolation_agents_listen_on_ports_they_name() {
    let Some(mut agent) = Agent::new() else {
        return;
    };
    agent.config.isolate = IsolateConfig::Never;
    programs_work(&agent);
    the_principals_files_are_out_of_reach(&mut agent);
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = free.local_addr().unwrap().port();
    drop(free);
    assert!(serves_on_localhost(&agent, port));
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

/// On Linux nono refuses UDP, isolated or not, also with the switch.
#[test]
fn local_udp_opens_udp_on_this_machine_and_nothing_to_others() {
    let Some(mut agent) = Agent::new() else {
        return;
    };
    std::fs::write(agent.path("work/network.py"), TRY_NETWORK).unwrap();
    let assert_tried = |agent: &Agent, local: &str| {
        let tried = agent.passes("python3 network.py");
        assert!(tried.contains(&format!("route socket {local}")), "{tried}");
        assert!(tried.contains(&format!("local udp {local}")), "{tried}");
        assert!(tried.contains("udp to others refused"), "{tried}");
        // In a network of its own on Linux there is no way to other machines to refuse.
        let no_way = cfg!(target_os = "linux") && tried.contains("Network is unreachable");
        assert!(tried.contains("tcp to others refused") || no_way, "{tried}");
    };
    assert_tried(&agent, "refused");
    agent.config.local_udp = true;
    let local = match cfg!(target_os = "macos") {
        true => "open",
        false => "refused",
    };
    assert_tried(&agent, local);
    agent.config.isolate = IsolateConfig::Never;
    assert_tried(&agent, local);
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

/// With a login of the principal's profile, which goes the way of those wf knows, as those are for
/// hosts on the internet.
#[test]
fn an_agent_sees_a_placeholder_of_its_login_and_the_upstream_gets_the_real_value() {
    let Some(mut agent) = Agent::new() else {
        return;
    };
    let (port, requests) = upstream();
    let hook = agent.path("before");
    let ran = agent.path("hook-ran");
    write_program(
        &hook,
        &format!("#!/bin/sh\necho yes > \"{}\"\n", ran.display()),
    );
    agent.write_profile(json!({
        "session_hooks": {"before": {"script": hook}},
        "network": {
            "credentials": ["test_login"],
            "custom_credentials": {"test_login": {
                "upstream": format!("http://127.0.0.1:{port}"),
                "credential_key": "env://TEST_LOGIN",
                "inject_header": "Authorization",
                "credential_format": "Bearer {}",
                "phantom_format": "placeholder-{}",
            }},
        },
    }));
    agent
        .environment
        .insert("TEST_LOGIN", "real-value".to_string());

    agent.passes("case \"$TEST_LOGIN\" in placeholder-?*) ;; *) false ;; esac");
    assert!(ran.exists(), "the hook of the principal ran too");

    // The parent of the shell is nono, which puts the real value in. On Linux it cannot be looked at.
    std::fs::write(agent.path("work/look.py"), LOOK_AT_PROCESS).unwrap();
    let own = agent.passes("TEST_LOGIN=real-\"\"value python3 look.py");
    assert!(own.contains("found"), "{own}");
    let nono = agent.passes("python3 look.py $PPID");
    let hidden = match cfg!(target_os = "macos") {
        true => "absent",
        false => "refused",
    };
    assert!(nono.contains(hidden), "{nono}");

    // It is not left in a file either while the agent runs, in a directory it cannot read.
    let logins = agent.path(".local/state/wf-logins");
    agent.fails(&format!("ls \"{}\"", logins.display()));
    let printed = agent.path("work/left");
    write_program(
        &hook,
        &format!(
            "#!/bin/sh\nls \"{}\" > \"{}\"\n",
            logins.display(),
            printed.display()
        ),
    );
    agent.passes("true");
    assert_eq!(std::fs::read_to_string(printed).unwrap(), "");

    let answer = agent.passes(
        "curl -sS --max-time 20 --noproxy \"*\" -H \"Authorization: Bearer $TEST_LOGIN\" \
         \"$TEST_LOGIN_BASE_URL/models\"",
    );
    assert!(answer.contains("hello"), "{answer}");
    let arrived = requests.recv().unwrap();
    assert!(arrived[0].starts_with("GET /models "), "{arrived:?}");
    let login = |line: &String| line.eq_ignore_ascii_case("authorization: Bearer real-value");
    assert!(arrived.iter().any(login), "{arrived:?}");
}

#[test]
fn a_login_wf_knows_is_a_placeholder_unless_the_login_proxy_is_off() {
    let Some(mut agent) = Agent::new() else {
        return;
    };
    agent
        .environment
        .insert("OPENAI_API_KEY", "real-value".to_string());
    agent.passes("case \"$OPENAI_API_KEY\" in sk-?*) ;; *) false ;; esac");
    agent.config.login_proxy = false;
    agent.passes("test \"$OPENAI_API_KEY\" = real-value");
}

/// Answers one request on `listener` as the daemon does, and returns what was asked.
fn answer_once(listener: &UnixListener, decision: &str) -> String {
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
fn a_domain_nobody_lists_is_asked_for_and_refused_when_nobody_answers() {
    for login_proxy in [true, false] {
        let Some(mut agent) = Agent::new() else {
            return;
        };
        agent.config.login_proxy = login_proxy;
        // Where agents do not write: nono does not start with one they could replace.
        let socket = agent.path("asked.sock");
        agent.approval_socket = Some(socket.clone());
        // What the proxy of nono answers when it is asked to connect.
        let connects = || {
            let output = agent.run(&[
                "curl",
                "-s",
                "-o",
                "/dev/null",
                "-w",
                "%{http_connect}",
                "--max-time",
                "30",
                "https://example.com/",
            ]);
            String::from_utf8_lossy(&output.stdout).into_owned()
        };

        assert_eq!(connects(), "403", "nobody listens");

        let listener = UnixListener::bind(&socket).unwrap();
        let answering = std::thread::spawn(move || {
            [
                answer_once(&listener, "denied"),
                answer_once(&listener, "granted_session"),
            ]
        });
        assert_eq!(connects(), "403", "denied");
        assert_eq!(connects(), "200", "allowed");
        for asked in answering.join().unwrap() {
            let asked: Value = serde_json::from_str(&asked).unwrap();
            assert_eq!(asked["request"]["capability_type"], "network");
            assert_eq!(asked["request"]["host"], "example.com");
            assert_eq!(asked["request"]["port"], 443);
        }
    }
}
