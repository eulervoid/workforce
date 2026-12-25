//! Confines agents, judges, the prepare command and checks, with a command of the principal's.
//!
//! wf knows what a process it starts needs, and what it must never reach; how that is enforced is
//! up to the command `[sandbox]` in the machine config names. wf puts it in front of the process,
//! starts it in the process's directory, and names an [`AccessFile`] in [`ACCESS_VARIABLE`]. A
//! command is only used once a probe ran through it ([`Probes`]), so a [`SandboxCommand`] is one that
//! passed. `wf sandbox init` writes one for nono ([`SandboxPreset`]).

mod probe;
mod template;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wf_core::autonomy::PermissionMode;
use wf_core::id::WorkforceId;
use wf_core::remedy::Remedy;
use wf_harness::{AcpAgentConfig, KnownHarness};

use crate::data_dir::DataDir;
use crate::machine_config::{EnvironmentConfig, SandboxCommandConfig};
pub(crate) use probe::Probes;
pub use probe::{Attempt, InsideProbe, ProbeOn, Probed, probe};
pub use template::{SandboxPreset, template_path};

/// The variable that names the access file to the sandbox command. What the command confines may
/// see it too, by which it can tell that it is in a sandbox.
pub const ACCESS_VARIABLE: &str = "WF_SANDBOX_ACCESS";

/// The variable in which a sandbox command may leave what agents in it are told with their brief,
/// such as how to find out why something is refused. The probe reads it inside, so it reaches only
/// the agents of that command.
pub const HINT_VARIABLE: &str = "WF_SANDBOX_HINT";

/// How a process is confined, ready to start it.
#[derive(Clone, Debug)]
pub enum Sandbox {
    Command(SandboxCommand),
    /// Not at all: see [`crate::machine_config::SandboxConfig::Off`].
    Off,
    /// By the machine itself: see [`crate::machine_config::SandboxConfig::External`].
    External,
}

/// A sandbox command that passed the probe.
#[derive(Clone, Debug)]
pub struct SandboxCommand {
    /// The program, as an absolute path, and its arguments.
    words: Vec<String>,
    /// The program, and the arguments that name a file.
    files: Vec<PathBuf>,
    /// What else it said it reads, such as its own config, when the probe ran through it.
    config_files: Vec<PathBuf>,
    /// Of the words and what is in the files.
    contents: blake3::Hash,
    /// What it tells agents, in [`HINT_VARIABLE`].
    hint: Option<String>,
}

/// Why nothing can be confined as the machine config says, so that no agent starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum SandboxFault {
    #[error("the machine config has no `[sandbox]` for agents and checks to run in")]
    NotSetUp,
    #[error("the sandbox command `{command}` {what}")]
    Command { command: String, what: String },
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
            SandboxFault::Command { .. } => Remedy::new(format!(
                "fix it, which `wf sandbox check` tries out, {without}"
            )),
        }
    }
}

/// What a process is let to touch besides its directory, and what of wf it must not.
pub struct Access<'a> {
    /// The workforce the process works for; none when a command is only tried out on a machine
    /// that has none yet.
    pub workforce: Option<WorkforceId>,
    /// The repository or directory the process works in, which it can write whole.
    pub directory: &'a Path,
    /// The git directory outside `directory` that git in it reads objects from, as the daemon
    /// knows it: what the repository in `directory` says of it is the agent's to change.
    pub git_directory: Option<&'a Path>,
    /// What else it has to read.
    pub read: Vec<PathBuf>,
    /// The socket of the daemon, which `wf` in the process talks to.
    pub socket: &'a Path,
    /// Where the daemon answers whether a domain may be reached that the command does not list;
    /// none for a process nobody is asked about. The process itself has no use for it.
    pub approval_socket: Option<&'a Path>,
    /// wf's data directory, which holds the keys of the device and of the principals.
    pub data_dir: &'a DataDir,
    /// The machine config, which says whether agents run in a sandbox at all.
    pub machine_config: Option<&'a Path>,
    /// The harness wf starts, which keeps its state in its directory in `data_dir`; none for a
    /// command, which starts no harness, and for a harness wf does not know.
    pub harness: Option<KnownHarness>,
    /// Where the command says which config files it reads, when it is tried out.
    pub report_config_files: Option<&'a Path>,
}

/// What the sandbox command is told, as JSON. Paths are absolute; those a process gets access to
/// exist, with symlinks resolved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccessFile {
    /// The id of the workforce the process works for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workforce: Option<WorkforceId>,
    /// Writable whole, `.git` included, and where the command is started.
    pub directory: PathBuf,
    /// Files and directories writable too.
    pub write: Vec<PathBuf>,
    /// Files and directories that have to be readable.
    pub read: Vec<PathBuf>,
    pub deny: DeniedAccess,
    /// The Unix sockets it connects to.
    pub sockets: Vec<PathBuf>,
    /// The Unix socket at which the command, not the process, may ask whether a domain it does
    /// not list may be reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_socket: Option<PathBuf>,
    /// Only when the command is tried out: the file in which it may name the config files it
    /// reads, one absolute path per line, so that it is tried out again once one changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_config_files: Option<PathBuf>,
}

/// What stays out of reach whatever else is allowed. In a path, `*` stands for any one name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeniedAccess {
    /// Neither read nor written.
    pub read_write: Vec<PathBuf>,
    /// Not written.
    pub write: Vec<PathBuf>,
}

impl Sandbox {
    /// What the permission mode of an agent amounts to here: allowing everything is only safe
    /// inside a sandbox.
    pub fn permissions(&self, mode: PermissionMode) -> PermissionMode {
        match (self, mode) {
            (Sandbox::Off, PermissionMode::Allow) => PermissionMode::Ask,
            (Sandbox::Off, PermissionMode::Ask | PermissionMode::Deny)
            | (Sandbox::Command(_) | Sandbox::External, _) => mode,
        }
    }

    /// What agents in it are told with their brief.
    pub(crate) fn hint(&self) -> Option<&str> {
        match self {
            Sandbox::Command(command) => command.hint.as_deref(),
            Sandbox::Off | Sandbox::External => None,
        }
    }

    /// What a pass of a check in this sandbox depends on: a pass says nothing about another
    /// sandbox, nor about the same command once its script was edited.
    pub(crate) fn key(&self) -> [u8; 32] {
        match self {
            Sandbox::Command(command) => *command.contents.as_bytes(),
            Sandbox::Off => *blake3::hash(b"off").as_bytes(),
            Sandbox::External => *blake3::hash(b"external").as_bytes(),
        }
    }

    /// `agent`, started in the directory by the sandbox command, which is told what `access` says
    /// in `access_file`; as it is without one.
    pub(crate) fn wrap(
        &self,
        access: &Access<'_>,
        agent: AcpAgentConfig,
        access_file: &Path,
    ) -> std::io::Result<AcpAgentConfig> {
        match self {
            Sandbox::Command(command) => command.wrap(access, &agent, access_file),
            Sandbox::Off | Sandbox::External => Ok(agent),
        }
    }
}

impl std::fmt::Display for Sandbox {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Sandbox::Command(command) => write!(formatter, "`{command}`"),
            Sandbox::Off => formatter.write_str("none"),
            Sandbox::External => formatter.write_str("the machine's own"),
        }
    }
}

impl std::fmt::Display for SandboxCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.words.join(" "))
    }
}

impl SandboxCommand {
    /// The command of `config` as it is on this machine now, which no probe ran through yet, and
    /// `config_files` as they are, which it said it reads.
    fn find(
        config: &SandboxCommandConfig,
        config_files: Vec<PathBuf>,
    ) -> Result<Self, SandboxFault> {
        let fault = |what: String| SandboxFault::Command {
            command: config.command.join(" "),
            what,
        };
        let (name, arguments) = config
            .command
            .split_first()
            .ok_or_else(|| fault("is empty".to_string()))?;
        let program = find_program(name)
            .ok_or_else(|| fault("is not there, or is not a program that can be run".into()))?;
        let mut words = vec![program.to_string_lossy().into_owned()];
        words.extend(arguments.iter().cloned());
        let files: Vec<PathBuf> = words
            .iter()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute() && path.is_file())
            .collect();
        let mut contents = blake3::Hasher::new();
        for word in &words {
            // Each with its length, so that no two commands share a hash.
            contents.update(&(word.len() as u64).to_le_bytes());
            contents.update(word.as_bytes());
        }
        for file in &files {
            let text = std::fs::read(file)
                .map_err(|error| fault(format!("cannot be read: {}: {error}", file.display())))?;
            contents.update(&(text.len() as u64).to_le_bytes());
            contents.update(&text);
        }
        for file in &config_files {
            let path = file.as_os_str().as_encoded_bytes();
            contents.update(&(path.len() as u64).to_le_bytes());
            contents.update(path);
            // One that is not there says something too: the command reads it once it is.
            match std::fs::read(file) {
                Ok(text) => {
                    contents.update(&(text.len() as u64).to_le_bytes());
                    contents.update(&text);
                }
                Err(_) => {
                    contents.update(&u64::MAX.to_le_bytes());
                }
            }
        }
        Ok(Self {
            words,
            files,
            config_files,
            contents: contents.finalize(),
            hint: None,
        })
    }

    fn wrap(
        &self,
        access: &Access<'_>,
        agent: &AcpAgentConfig,
        access_file: &Path,
    ) -> std::io::Result<AcpAgentConfig> {
        let home = access
            .harness
            .map(|harness| (harness, access.data_dir.harness_home(harness)));
        if let Some((_, home)) = &home {
            std::fs::create_dir_all(home)?;
        }
        if let Some(parent) = access_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            access_file,
            serde_json::to_vec_pretty(&self.access_file(access))?,
        )?;
        // A harness is started where the daemon runs, so the shell goes to the directory first.
        let mut wrapped = AcpAgentConfig::new("/bin/sh")
            .arg("-c")
            .arg(r#"cd "$1" && shift && exec "$@""#)
            .arg("sh")
            .arg(access.directory.to_string_lossy())
            .args(self.words.iter().cloned())
            .arg(agent.command().to_string_lossy())
            .args(agent.arguments())
            .envs(agent.environment())
            .env(ACCESS_VARIABLE, access_file.to_string_lossy());
        if let Some((harness, home)) = home {
            for (name, value) in harness_variables(harness, &home) {
                wrapped = wrapped.env(name, value);
            }
        }
        Ok(wrapped)
    }

    fn access_file(&self, access: &Access<'_>) -> AccessFile {
        let there = |paths: Vec<PathBuf>| -> Vec<PathBuf> {
            paths
                .iter()
                .filter_map(|path| path.canonicalize().ok())
                .collect()
        };
        let mut read = access.read.clone();
        read.push(access.data_dir.bin());
        read.extend(access.git_directory.map(Path::to_path_buf));
        // Git does nothing when it cannot read its global config.
        read.extend(git_config());

        // With these an agent signs as the device or the principal, has the daemon act for the
        // principal, or turns its sandbox off.
        let mut read_write = access.data_dir.secrets();
        read_write.extend(
            access
                .machine_config
                .and_then(Path::parent)
                .map(Path::to_path_buf),
        );
        // With these an agent changes what confines it, or has git run its code outside the
        // sandbox the next time the principal runs git.
        let mut write = self.files.clone();
        write.extend(self.config_files.iter().cloned());
        write.extend(git_config());
        AccessFile {
            workforce: access.workforce,
            directory: resolved(access.directory),
            write: there(
                access
                    .harness
                    .map(|harness| access.data_dir.harness_home(harness))
                    .into_iter()
                    .collect(),
            ),
            read: there(read),
            deny: DeniedAccess {
                read_write: as_written_and_resolved(read_write),
                write: as_written_and_resolved(write),
            },
            sockets: vec![resolved(access.socket)],
            approval_socket: access.approval_socket.map(resolved),
            report_config_files: access.report_config_files.map(Path::to_path_buf),
        }
    }
}

/// The program `name` stands for: an absolute path as it is, a name in a directory of `PATH`.
fn find_program(name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let runs = |path: &Path| {
        std::fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    };
    if name.contains('/') {
        return Some(PathBuf::from(name)).filter(|path| path.is_absolute() && runs(path));
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(name))
        .find(|path| path.is_absolute() && runs(path))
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

/// `path` with the symlinks resolved of as much of it as exists.
fn resolved(path: &Path) -> PathBuf {
    path.ancestors()
        .find_map(|ancestor| {
            let real = ancestor.canonicalize().ok()?;
            let rest = path.strip_prefix(ancestor).ok()?;
            // Joining nothing would end the path in a `/`.
            Some(real.components().chain(rest.components()).collect())
        })
        .unwrap_or_else(|| path.to_path_buf())
}

/// `paths` as they are, and where they lead: a deny has to hold for the link, which could be
/// replaced, and for what it names.
fn as_written_and_resolved(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut both = Vec::new();
    for path in paths {
        let real = resolved(&path);
        for path in [path, real] {
            if !both.contains(&path) {
                both.push(path);
            }
        }
    }
    both
}

/// The variables that have `harness` keep its config, state and sessions in `home`. The machine
/// config may set them otherwise, such as to the principal's own directory of the harness, which
/// the sandbox command then has to let it write.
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

/// What the principal can do when `harness`, run by a sandbox command with its state in `home`, says that it
/// needs a login; none when `environment` sets or inherits the variable of its directory, so that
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
             `ANTHROPIC_API_KEY`, with `[environment] set`; or, on macOS, have the sandbox \
             command let them read the login keychain; or set `CLAUDE_CONFIG_DIR` to `~/.claude` \
             with `[environment] set` and have the sandbox command let them write `~/.claude`"
        }
        KnownHarness::Codex => {
            "give agents `CODEX_API_KEY` or `OPENAI_API_KEY` with `[environment] set`; or set \
             `CODEX_HOME` to `~/.codex` with `[environment] set` and have the sandbox command let \
             them write `~/.codex`"
        }
        KnownHarness::GeminiCli => {
            "give agents `GEMINI_API_KEY` with `[environment] set`; or set `GEMINI_CLI_HOME` to \
             `~` with `[environment] set` and have the sandbox command let them write `~/.gemini`"
        }
        KnownHarness::Opencode => {
            "give agents the API key of the provider with `[environment] set`; or set \
             `XDG_DATA_HOME` to `~/.local/share` with `[environment] set` and have the sandbox \
             command let them write `~/.local/share/opencode`"
        }
    };
    Some(format!(
        "in the sandbox, {} keeps its state in {home} and does not find the principal's login there: {ways}",
        harness.name()
    ))
}

#[cfg(test)]
mod tests;
