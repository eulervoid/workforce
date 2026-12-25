//! The script `wf sandbox init` writes, with nono itself: what runs in it works, and what must not
//! does not. Skipped where nono is not installed, and in a sandbox, as none starts in another.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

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

    /// Lets agents write `directory` too, as the principal does at the start of the script.
    fn allow_write(&self, directory: &std::path::Path) {
        let allowed = format!("\"write\": [\"{}\"]", directory.display());
        self.edit("\"write\": []", &allowed);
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

/// What an agent cannot write anywhere, unless the principal allows it at the start of the script.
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
    templated.allow_write(&cache);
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
            "read: (.read + ",
            "read: ((.read | map(select(endswith(\"/log\") | not))) + ",
        );
        let (passed, said) = templated.wf(&["sandbox", "check"]);
        assert!(!passed, "{said}");
        assert!(said.contains("cannot look at the log"), "{said}");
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
    let Some(templated) = Templated::new() else {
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
    let config = templated
        .wf
        .root
        .path()
        .join("config/workforce/config.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    let with_login = format!("{text}\n[environment]\nset = {{ TEST_LOGIN = \"real-value\" }}\n");
    std::fs::write(&config, with_login).unwrap();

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

#[test]
fn a_login_that_a_killed_nono_left_in_a_file_is_removed_by_the_next_start_and_no_other() {
    let Some(templated) = Templated::new() else {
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
