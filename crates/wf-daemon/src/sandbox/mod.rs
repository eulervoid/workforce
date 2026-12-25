//! Confines agents, judges, the prepare command and checks.
//!
//! wf knows what a process it starts needs, and what it must never reach ([`Access`]); [`wf_nono`]
//! enforces it with nono. nono is only used once a probe ran in it ([`Probes`]), so a
//! [`ProbedNono`] is one that passed.

mod probe;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wf_core::autonomy::PermissionMode;
use wf_core::remedy::Remedy;
use wf_harness::{AcpAgentConfig, KnownHarness};
use wf_nono::{AccessRules, Isolation, LoginFiles, Nono, NonoError, Variable};

use crate::data_dir::DataDir;
use crate::machine_config::EnvironmentConfig;
pub(crate) use probe::Probes;
pub use probe::{Attempt, InsideProbe, ProbeOn, Probed, probe};

/// How a process is confined, ready to start it.
#[derive(Clone, Debug)]
pub enum Sandbox {
    Nono(Box<ProbedNono>),
    /// Not at all: see [`crate::machine_config::SandboxConfig::Off`].
    Off,
    /// By the machine itself: see [`crate::machine_config::SandboxConfig::External`].
    External,
}

/// A nono that passed the probe, with the profile that applies.
#[derive(Clone, Debug)]
pub struct ProbedNono {
    nono: Nono,
    isolation: Isolation,
    version: wf_nono::Version,
    /// What a pass of a check in it depends on.
    key: [u8; 32],
}

/// Why nothing can be confined as the machine config says, so that no agent starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SandboxFault {
    #[error("the machine config has no `[sandbox]` for agents and checks to run in")]
    NotSetUp,
    /// nono, its version, a profile, or what the probe found.
    #[error("{what}")]
    Nono { what: String },
}

impl From<NonoError> for SandboxFault {
    fn from(error: NonoError) -> Self {
        Self::Nono {
            what: error.to_string(),
        }
    }
}

impl SandboxFault {
    /// What the principal does about it.
    pub fn remedy(&self) -> Remedy {
        let without = "or set `kind = \"off\"` under `[sandbox]` in the machine config to run agents \
                       without a sandbox";
        match self {
            SandboxFault::NotSetUp => {
                Remedy::new(format!("set one up with `wf sandbox init`, {without}"))
            }
            SandboxFault::Nono { .. } => Remedy::new(format!(
                "fix it, which `wf sandbox check` tries out, {without}"
            )),
        }
    }
}

/// What a process is let to touch besides its directory, and what of wf it must not.
pub struct Access<'a> {
    /// The repository or directory the process works in, which it can write whole.
    pub directory: &'a Path,
    /// The git directory outside `directory` that git in it reads objects from, as the daemon
    /// knows it: what the repository in `directory` says of it is the agent's to change.
    pub git_directory: Option<&'a Path>,
    /// What else it has to read.
    pub read: Vec<PathBuf>,
    /// The socket of the daemon, which `wf` in the process talks to.
    pub socket: &'a Path,
    /// Where the daemon answers nono whether a domain may be reached that is not listed; none for
    /// a process nobody is asked about. The process itself has no use for it.
    pub approval_socket: Option<&'a Path>,
    /// wf's data directory, which holds the keys of the device and of the principals.
    pub data_dir: &'a DataDir,
    /// The machine config, which says whether agents run in a sandbox at all.
    pub machine_config: Option<&'a Path>,
    /// The harness wf starts, which keeps its state in its directory in `data_dir`; none for a
    /// command, which starts no harness, and for a harness wf does not know.
    pub harness: Option<KnownHarness>,
}

/// A process with the sandbox and the environment it gets, to be started once.
#[derive(Debug)]
pub(crate) struct Confined {
    pub command: AcpAgentConfig,
    /// To keep until the process said something or ended.
    pub logins: Option<LoginFiles>,
}

impl Sandbox {
    /// What the permission mode of an agent amounts to here: allowing everything is only safe
    /// inside a sandbox.
    pub fn permissions(&self, mode: PermissionMode) -> PermissionMode {
        match (self, mode) {
            (Sandbox::Off, PermissionMode::Allow) => PermissionMode::Ask,
            (Sandbox::Off, PermissionMode::Ask | PermissionMode::Deny)
            | (Sandbox::Nono(_) | Sandbox::External, _) => mode,
        }
    }

    /// What agents in it are told with their brief.
    pub(crate) fn hint(&self) -> Option<&'static str> {
        match self {
            Sandbox::Nono(_) => Some(wf_nono::HINT),
            Sandbox::Off | Sandbox::External => None,
        }
    }

    /// What a pass of a check in this sandbox depends on: a pass says nothing about another
    /// sandbox, nor about nono with another profile.
    pub(crate) fn key(&self) -> [u8; 32] {
        match self {
            Sandbox::Nono(nono) => nono.key,
            Sandbox::Off => *blake3::hash(b"off").as_bytes(),
            Sandbox::External => *blake3::hash(b"external").as_bytes(),
        }
    }

    /// `command` in the sandbox, with what `access` says and the environment `environment` gives it.
    /// The profile of nono is written to `profile_file`.
    pub(crate) fn confine(
        &self,
        access: &Access<'_>,
        environment: &EnvironmentConfig,
        command: AcpAgentConfig,
        profile_file: &Path,
    ) -> Result<Confined, NonoError> {
        let (command, environment, logins) = match self {
            Sandbox::Nono(nono) => {
                let (command, environment, logins) =
                    nono.wrap(access, environment.clone(), command, profile_file)?;
                (command, environment, Some(logins))
            }
            Sandbox::Off | Sandbox::External => (command, environment.clone(), None),
        };
        Ok(Confined {
            command: crate::environment::confine(
                command,
                &environment,
                crate::environment::daemon_variables(),
            ),
            logins,
        })
    }
}

impl std::fmt::Display for Sandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Sandbox::Nono(nono) => write!(formatter, "nono {}", nono.version),
            Sandbox::Off => formatter.write_str("none"),
            Sandbox::External => formatter.write_str("the machine's own"),
        }
    }
}

impl ProbedNono {
    fn wrap(
        &self,
        access: &Access<'_>,
        mut environment: EnvironmentConfig,
        command: AcpAgentConfig,
        profile_file: &Path,
    ) -> Result<(AcpAgentConfig, EnvironmentConfig, LoginFiles), NonoError> {
        let mut variables = command.environment().clone();
        if let Some(harness) = access.harness {
            let home = access.data_dir.harness_home(harness);
            std::fs::create_dir_all(&home).map_err(|error| NonoError::Io {
                path: home.clone(),
                error,
            })?;
            for (name, value) in harness_variables(harness, &home) {
                variables.insert(name.to_string(), value);
            }
        }
        // As `environment::confine` gives them to the process.
        let value_of = |name: &str| {
            if let Some(value) = environment.set.get(name) {
                return Some(value.clone());
            }
            match environment
                .inherit
                .iter()
                .any(|inherited| inherited == name)
            {
                true => std::env::var(name).ok(),
                false => variables.get(name).cloned(),
            }
        };
        let confined =
            self.nono
                .confine(self.isolation, &access.rules(), profile_file, &value_of)?;
        for (name, change) in confined.variables {
            variables.remove(&name);
            environment.inherit.retain(|inherited| *inherited != name);
            match change {
                Variable::Set(value) => environment.set.insert(name, value),
                Variable::Removed => environment.set.remove(&name),
            };
        }
        // A harness is started where the daemon runs, so the shell goes to the directory first.
        let wrapped = AcpAgentConfig::new("/bin/sh")
            .arg("-c")
            .arg(r#"cd "$1" && shift && exec "$@""#)
            .arg("sh")
            .arg(access.directory.to_string_lossy())
            .args(confined.words)
            .arg(command.command().to_string_lossy())
            .args(command.arguments())
            .envs(variables);
        Ok((wrapped, environment, confined.logins))
    }
}

impl Access<'_> {
    fn rules(&self) -> AccessRules {
        let mut read = self.read.clone();
        read.push(self.data_dir.bin());
        read.extend(self.git_directory.map(Path::to_path_buf));
        // Git does nothing when it cannot read its global config.
        read.extend(git_config());

        // With these an agent signs as the device or the principal, has the daemon act for the
        // principal, or turns its sandbox off.
        let mut denied = self.data_dir.secrets();
        denied.extend(
            self.machine_config
                .and_then(Path::parent)
                .map(Path::to_path_buf),
        );
        AccessRules {
            directory: self.directory.to_path_buf(),
            write: self
                .harness
                .map(|harness| self.data_dir.harness_home(harness))
                .into_iter()
                .collect(),
            read,
            sockets: vec![self.socket.to_path_buf()],
            approval_socket: self.approval_socket.map(Path::to_path_buf),
            denied,
            // With these an agent has git run its code outside the sandbox the next time the
            // principal runs git.
            not_written: git_config(),
        }
    }
}

/// Where git reads the principal's config, by which it can be made to run any program: the files,
/// and the directory with what they go with, such as the global ignore list.
fn git_config() -> Vec<PathBuf> {
    let variable = |name: &str| {
        std::env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = variable("HOME");
    let config =
        variable("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|home| home.join(".config")));
    home.map(|home| home.join(".gitconfig"))
        .into_iter()
        .chain(config.map(|config| config.join("git")))
        .chain(wf_vcs::config::global_configs())
        .collect()
}

/// The variables that have `harness` keep its config, state and sessions in `home`. The machine
/// config may set them otherwise, such as to the principal's own directory of the harness, which
/// their nono profile then has to let it write.
fn harness_variables(harness: KnownHarness, home: &Path) -> Vec<(&'static str, String)> {
    let below = |name: &str| home.join(name).to_string_lossy().into_owned();
    let home = home.to_string_lossy().into_owned();
    match harness {
        KnownHarness::ClaudeCode => {
            let mut variables = vec![("CLAUDE_CONFIG_DIR", home)];
            // With its config directory moved, Claude Code looks for its login in a keychain item
            // named after the directory; empty, this keeps it to the item of the principal's login.
            // Not documented by Claude Code: should it go, the login error says what else to do.
            if cfg!(target_os = "macos") {
                variables.push(("CLAUDE_SECURESTORAGE_CONFIG_DIR", String::new()));
            }
            variables
        }
        KnownHarness::Codex => vec![("CODEX_HOME", home)],
        KnownHarness::GeminiCli => vec![("GEMINI_CLI_HOME", home)],
        // `wf` in the session finds the data directory through `WF_DATA_DIR`.
        KnownHarness::Opencode => vec![
            ("XDG_DATA_HOME", below("data")),
            ("XDG_STATE_HOME", below("state")),
            ("XDG_CACHE_HOME", below("cache")),
        ],
    }
}

/// What the principal can do when `harness`, run in nono with its state in `home`, says that it needs a
/// login; none when `environment` sets or inherits the variable of its directory, so that
/// it keeps its state where the principal chose.
pub(crate) fn login_help(
    harness: KnownHarness,
    home: &Path,
    environment: &EnvironmentConfig,
) -> Option<String> {
    let (variable, _) = harness_variables(harness, home)[0];
    if environment.set.contains_key(variable)
        || environment.inherit.iter().any(|name| name == variable)
    {
        return None;
    }
    let home = home.display();
    let ways = match harness {
        KnownHarness::ClaudeCode => {
            "give agents a token from `claude setup-token` as `CLAUDE_CODE_OAUTH_TOKEN`, or \
             `ANTHROPIC_API_KEY`, with `[environment] set`; or, on macOS, let them read the login \
             keychain with `keychain = true` under `[sandbox]`; or set `CLAUDE_CONFIG_DIR` to \
             `~/.claude` with `[environment] set` and let them write `~/.claude` in a nono profile"
        }
        KnownHarness::Codex => {
            "give agents `CODEX_API_KEY` or `OPENAI_API_KEY` with `[environment] set`; or set \
             `CODEX_HOME` to `~/.codex` with `[environment] set` and let them write `~/.codex` in \
             a nono profile"
        }
        KnownHarness::GeminiCli => {
            "give agents `GEMINI_API_KEY` with `[environment] set`; or set `GEMINI_CLI_HOME` to \
             `~` with `[environment] set` and let them write `~/.gemini` in a nono profile"
        }
        KnownHarness::Opencode => {
            "give agents the API key of the provider with `[environment] set`; or set \
             `XDG_DATA_HOME` to `~/.local/share` with `[environment] set` and let them write \
             `~/.local/share/opencode` in a nono profile"
        }
    };
    Some(format!(
        "in the sandbox, {} keeps its state in {home} and does not find the principal's login there: {ways}",
        harness.name()
    ))
}

#[cfg(test)]
mod tests;
