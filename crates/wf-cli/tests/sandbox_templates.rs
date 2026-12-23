//! The scripts `wf sandbox init` writes, with nono and Fence themselves: what runs in them works,
//! and what must not does not. Skipped where they are not installed, and in a sandbox, as none
//! starts in another.

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

mod common;

use common::{Sandbox, output};

/// A workforce whose checks run in the sandbox of a template.
struct Templated {
    wf: Sandbox,
    script: PathBuf,
}

impl Templated {
    /// Set up with `wf sandbox init`, which tried it out; none where `program` cannot run.
    fn new(program: &str) -> Option<Self> {
        let (templated, set_up, said) = Self::init(program)?;
        assert!(set_up, "{said}");
        Some(templated)
    }

    /// As [`Self::new`], with whether it passed the probe and what `wf sandbox init` printed.
    fn init(program: &str) -> Option<(Self, bool, String)> {
        if wf_core::testing::skip_in_sandbox("a sandbox does not start in another") {
            return None;
        }
        for needed in [program, "jq"] {
            if Command::new(needed).arg("--version").output().is_err() {
                eprintln!("skipped: {needed} is not installed");
                return None;
            }
        }
        let wf = Sandbox::outside_temporary_files();
        wf_vcs::testing::init_repository(&wf.repository);
        wf.run(&["init", "--name", "demo"]);
        let templated = Self {
            script: wf
                .root
                .path()
                .join("config/workforce/sandbox")
                .join(program),
            wf,
        };
        let (set_up, said) = templated.wf(&["sandbox", "init", program]);
        Some((templated, set_up, said))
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

/// What works in every template.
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
    let Some(templated) = Templated::new("nono") else {
        return;
    };
    programs_work(&templated);
    the_principals_files_are_not_written(&templated);

    assert!(serves_on_localhost(&templated, 0));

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

/// Where the machine does not let nono give agents a localhost and a `/tmp` of their own.
#[cfg(target_os = "linux")]
#[test]
fn in_nono_without_isolation_agents_listen_on_ports_they_name() {
    let Some(templated) = Templated::new("nono") else {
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

/// Fence restricts no Unix sockets on Linux, so that an agent could have systemd or Docker run
/// anything outside.
#[cfg(target_os = "linux")]
#[test]
fn fence_does_not_pass_the_probe_on_linux() {
    let Some((_, passed, said)) = Templated::init("fence") else {
        return;
    };
    assert!(!passed, "{said}");
    assert!(said.contains("can connect to other sockets"), "{said}");
}

#[cfg(target_os = "macos")]
#[test]
fn in_fence_programs_work_and_the_principals_files_are_not_written() {
    let Some(templated) = Templated::new("fence") else {
        return;
    };
    programs_work(&templated);
    the_principals_files_are_not_written(&templated);

    // `cat` where it may share its program with the denied `chroot`, and a list of the directory
    // the shell is in, which may be in the Nix store.
    templated.passes(
        "echo x > file && cat file && ls \"$(dirname \"$(readlink -f \"$(command -v sh)\")\")\"",
    );
    templated.fails("echo key > key.pem");
    assert!(serves_on_localhost(&templated, 0));
}
