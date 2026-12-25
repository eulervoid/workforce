//! Keeps logins from agents: they see a placeholder, and the proxy of nono puts the real value into
//! their requests to the host it is for. So an agent uses a login while it runs, but cannot take it
//! along.
//!
//! nono gets the values in files. On macOS a process can read the environment of every other of the
//! principal's but that of Apple's programs, so no program wf starts has a login in its own.

use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::machine::{Machine, make_private};
use crate::{NonoError, Variable};

/// A variable that holds a login, and how nono puts it into requests: into `header`, in place of
/// `{}` in `format`. Harnesses refuse a placeholder that does not look like a login of theirs.
pub(crate) struct Login {
    pub variable: &'static str,
    pub host: &'static str,
    header: &'static str,
    format: &'static str,
    placeholder: &'static str,
}

const fn login(
    variable: &'static str,
    host: &'static str,
    (header, format): (&'static str, &'static str),
    placeholder: &'static str,
) -> Login {
    Login {
        variable,
        host,
        header,
        format,
        placeholder,
    }
}

const BEARER: (&str, &str) = ("Authorization", "Bearer {}");

/// The logins wf keeps from agents. If several of one host are set, the first here is used for all.
pub(crate) const LOGINS: [Login; 8] = [
    login(
        "ANTHROPIC_API_KEY",
        "api.anthropic.com",
        ("x-api-key", "{}"),
        "sk-ant-api03-{}",
    ),
    login(
        "CLAUDE_CODE_OAUTH_TOKEN",
        "api.anthropic.com",
        BEARER,
        "sk-ant-oat01-{}",
    ),
    login("CODEX_API_KEY", "api.openai.com", BEARER, "sk-{}"),
    login("OPENAI_API_KEY", "api.openai.com", BEARER, "sk-{}"),
    login(
        "GEMINI_API_KEY",
        "generativelanguage.googleapis.com",
        GOOGLE,
        "AIza{}",
    ),
    login(
        "GOOGLE_GENERATIVE_AI_API_KEY",
        "generativelanguage.googleapis.com",
        GOOGLE,
        "AIza{}",
    ),
    login(
        "MISTRAL_API_KEY",
        "api.mistral.ai",
        BEARER,
        "placeholder-{}",
    ),
    login("OPENROUTER_API_KEY", "openrouter.ai", BEARER, "sk-or-v1-{}"),
];

const GOOGLE: (&str, &str) = ("x-goog-api-key", "{}");

impl Login {
    /// The name of its route. nono sets `<name>_BASE_URL` too, so it is not that of the provider: a
    /// harness with e.g. `ANTHROPIC_BASE_URL` takes nono for a gateway and leaves out what only the
    /// provider itself understands. So harnesses connect as always, and nono opens the TLS
    /// connection.
    pub(crate) fn route(&self) -> String {
        self.variable.to_ascii_lowercase()
    }

    /// The route, with the value in `file`.
    pub(crate) fn credential(&self, file: &Path) -> Value {
        json!({
            "upstream": format!("https://{}", self.host),
            "credential_key": file_reference(file),
            "env_var": self.variable,
            "inject_header": self.header,
            "credential_format": self.format,
            "phantom_format": self.placeholder,
        })
    }
}

pub(crate) fn file_reference(file: &Path) -> String {
    format!("file://{}", file.display())
}

/// The directory of the files, the same for every run, so that each removes what a killed one left.
/// In the home of the principal and nowhere agents may write: on Linux nono cannot deny a directory
/// in one it allows.
pub(crate) fn directory(machine: &Machine) -> PathBuf {
    machine.home.join(".local/state/wf-logins")
}

/// Tells the files of the runs of this process apart.
static RUNS: AtomicU64 = AtomicU64::new(0);

/// The logins of one run, in files that only the principal can read and that agents are denied.
/// nono removes them once it has read them, before it starts the agent, and dropping this does so in
/// case it did not get that far. Dropped before nono read them, nono does not start.
#[must_use = "nono reads the logins as it starts, and dropping this removes them"]
#[derive(Debug)]
pub struct LoginFiles {
    directory: PathBuf,
    /// The id of this process, by which a later one tells whether it still runs, and of the run.
    prefix: String,
    files: Vec<PathBuf>,
}

impl LoginFiles {
    /// None yet. Removes what runs left whose process is gone.
    pub(crate) fn new(machine: &Machine) -> Self {
        let directory = directory(machine);
        // Not there before the first login.
        for entry in std::fs::read_dir(&directory)
            .into_iter()
            .flatten()
            .flatten()
        {
            if !owner_runs(&entry.path()) {
                // Another start may have removed it meanwhile.
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Self {
            directory,
            prefix: format!(
                "{}.{}",
                std::process::id(),
                RUNS.fetch_add(1, Ordering::Relaxed)
            ),
            files: Vec::new(),
        }
    }

    /// Puts the value of `variable` in a file, and returns that.
    pub(crate) fn add(&mut self, variable: &str, value: &str) -> Result<PathBuf, NonoError> {
        self.write(variable, value, 0o600)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// A program that removes the files and itself, and then becomes `next`: nono runs one hook
    /// before it starts the agent.
    pub(crate) fn removing_hook(
        &mut self,
        machine: &Machine,
        next: Option<&Path>,
    ) -> Result<PathBuf, NonoError> {
        let remove = machine
            .find_program("rm")
            .unwrap_or_else(|| PathBuf::from("/bin/rm"));
        let path = self.path("before");
        let words: Vec<String> = [remove.as_path(), Path::new("-f")]
            .into_iter()
            .chain(self.files.iter().map(PathBuf::as_path))
            .chain([path.as_path()])
            .map(quoted)
            .collect();
        let mut script = format!("#!/bin/sh\n{}\n", words.join(" "));
        if let Some(next) = next {
            script.push_str(&format!("exec {}\n", quoted(next)));
        }
        self.write("before", &script, 0o700)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(format!("{}.{name}", self.prefix))
    }

    fn write(&mut self, name: &str, text: &str, mode: u32) -> Result<PathBuf, NonoError> {
        make_private(&self.directory)?;
        let path = self.path(name);
        // One of an earlier process that had the id of this one.
        let _ = std::fs::remove_file(&path);
        // Before it is written, so that a file that is written in part is removed too.
        self.files.push(path.clone());
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&path)
            .and_then(|mut file| file.write_all(text.as_bytes()))
            .map_err(NonoError::io(&path))?;
        Ok(path)
    }
}

impl Drop for LoginFiles {
    fn drop(&mut self) {
        for file in &self.files {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// Whether the process still runs that `path` is of, whose name starts with its id.
fn owner_runs(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let owner = name.split('.').next().and_then(|id| id.parse().ok());
    owner.is_some_and(|id: i32| {
        // Zero and below would name process groups.
        id > 0
            && nix::sys::signal::kill(nix::unistd::Pid::from_raw(id), None)
                != Err(nix::errno::Errno::ESRCH)
    })
}

/// `word` as the shell takes it for one word.
fn quoted(word: &Path) -> String {
    format!("'{}'", word.to_string_lossy().replace('\'', r"'\''"))
}

/// What the agent gets in place of the second login of a host. It means nothing: nono replaces the
/// header of every request to the host, whatever is in it.
pub(crate) fn placeholder() -> Variable {
    Variable::Set("placeholder".to_string())
}
