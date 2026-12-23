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
    /// None where `program` cannot run.
    fn new(program: &str) -> Option<Self> {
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
        let set_up = templated.wf(&["sandbox", "init", program]);
        assert!(set_up.0, "{}", set_up.1);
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
        let text = std::fs::read_to_string(&self.script).unwrap();
        let allowed = format!("\"write\": [\"{}\"]", directory.display());
        assert!(text.contains("\"write\": []"));
        std::fs::write(&self.script, text.replacen("\"write\": []", &allowed, 1)).unwrap();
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

    // A test that serves on localhost.
    if Command::new("python3").arg("--version").output().is_ok() {
        templated.passes(
            "python3 -c 'import socket; s = socket.create_server((\"127.0.0.1\", 0)); \
             socket.create_connection(s.getsockname())'",
        );
    }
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

    // A script that does not pass on what has to be readable fails the probe.
    let text = std::fs::read_to_string(&templated.script).unwrap();
    let read = "read: (.read + ";
    assert!(text.contains(read));
    std::fs::write(
        &templated.script,
        text.replace(
            read,
            "read: ((.read | map(select(endswith(\"/log\") | not))) + ",
        ),
    )
    .unwrap();
    let (passed, said) = templated.wf(&["sandbox", "check"]);
    assert!(!passed, "{said}");
    assert!(said.contains("cannot look at the log"), "{said}");
}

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
    // On Linux Fence ignores a deny of `<directory>/**/*.pem`, as the script says.
    if cfg!(target_os = "macos") {
        templated.fails("echo key > key.pem");
    }
}
