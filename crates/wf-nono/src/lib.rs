//! Runs a process in nono (https://nono.sh): the only crate that knows it.
//!
//! wf says what a process needs and what it must never reach ([`AccessRules`]), and the machine
//! config what else is on ([`NonoConfig`]) and which profile of the principal's applies. From these
//! this writes one complete profile and gives the command that runs the process in it
//! ([`Nono::confine`]). What wf denies wins over the principal's profile.

mod logins;
mod machine;
mod profile;
mod rules;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub use semver::Version;
use serde::Deserialize;

pub use logins::LoginFiles;
pub use machine::Machine;
use machine::as_written_and_resolved;
use profile::{Profile, Protected};

/// The oldest version of nono wf runs: older ones have known holes.
const REQUIRED: Version = Version::new(0, 84, 0);

/// The newest version of nono wf was tested with. A newer one is used too, and the principal told.
const TESTED: Version = Version::new(0, 84, 0);

/// What agents in nono are told with their brief.
pub const HINT: &str = "You run in a sandbox of nono. When a path or a domain is refused, `nono why \
    --self --path <path> --op read` (or `write`) and `nono why --self --host <host>` say why. You \
    cannot allow it yourself: if you need it, ask your principal.";

/// The switches of `[sandbox]`. Those of one system change nothing on the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NonoConfig {
    /// Agents see only a placeholder of the logins wf knows, and nono's proxy puts in the real one.
    pub login_proxy: bool,
    /// Agents use the GPU, and with it the graphics driver.
    pub gpu: bool,
    /// On macOS: agents read the login keychain, with what other programs keep there.
    pub keychain: bool,
    /// On macOS: agents use UDP on localhost, and see the network interfaces and routes.
    pub local_udp: bool,
    pub isolate: IsolateConfig,
}

impl Default for NonoConfig {
    fn default() -> Self {
        Self {
            login_proxy: true,
            gpu: false,
            keychain: false,
            local_udp: false,
            isolate: IsolateConfig::Auto,
        }
    }
}

/// On Linux: whether agents get a localhost and a `/tmp` of their own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IsolateConfig {
    /// Where the machine lets nono do so.
    #[default]
    Auto,
    Always,
    Never,
}

/// Whether what runs in nono shares the localhost and the `/tmp` of the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Isolation {
    Own,
    Shared,
}

impl IsolateConfig {
    /// What to try on this machine, the first that works to be used.
    pub fn to_try(self) -> &'static [Isolation] {
        if cfg!(not(target_os = "linux")) {
            return &[Isolation::Shared];
        }
        match self {
            Self::Auto => &[Isolation::Own, Isolation::Shared],
            Self::Always => &[Isolation::Own],
            Self::Never => &[Isolation::Shared],
        }
    }
}

/// The name of a profile of the principal's, in the directory nono keeps them in.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub struct ProfileName(String);

impl ProfileName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProfileName {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl TryFrom<String> for ProfileName {
    type Error = String;

    /// What nono takes for a name, and so no path.
    fn try_from(name: String) -> Result<Self, String> {
        let is_name = !name.is_empty()
            && !name.starts_with('-')
            && !name.ends_with('-')
            && name
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || letter == '-');
        if is_name {
            Ok(Self(name))
        } else {
            Err(format!(
                "`{name}` is not the name of a nono profile: it has only letters, digits and hyphens"
            ))
        }
    }
}

/// Which profile applies.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ChosenProfile {
    /// The principal's `default`, if there is one, and else none: only what wf allows.
    Default,
    /// The one the machine config names.
    Named {
        name: ProfileName,
        /// The key that names it.
        by: String,
    },
}

/// Why nothing runs in nono.
#[derive(Debug, thiserror::Error)]
pub enum NonoError {
    #[error("nono is not installed: https://nono.sh")]
    NotInstalled,
    #[error("nono {REQUIRED} or later is needed, not {0}")]
    TooOld(Version),
    #[error("`{program} --version` does not say its version: {said}")]
    NoVersion { program: PathBuf, said: String },
    #[error("there is no nono profile `{name}`, which {named_by} names, looked for at {file}")]
    NoProfile {
        name: String,
        named_by: String,
        file: PathBuf,
    },
    /// Not JSON, or not a profile that wf takes: `problem` has the line, or the key.
    #[error("{file}: {problem}")]
    Profile { file: PathBuf, problem: String },
    #[error("{file}: {key}: {why}")]
    Refused {
        file: PathBuf,
        key: String,
        why: String,
    },
    /// What wf itself lets agents write has something in it that they must not.
    #[error("agents would write {path}, which they must not, as they may write in {writable}")]
    Unprotected { path: PathBuf, writable: PathBuf },
    #[error("{0} is not a directory of yours")]
    NotYours(PathBuf),
    #[error("{path}: {error}")]
    Io {
        path: PathBuf,
        error: std::io::Error,
    },
}

impl NonoError {
    fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Self {
        let path = path.to_path_buf();
        move |error| Self::Io { path, error }
    }
}

/// What a process needs and what it must never reach. Of what it needs, a path that does not exist
/// is left out. A path that is a link is denied as the link and as what it leads to, and in a denied
/// one `*` stands for any one name.
#[derive(Clone, Debug, Default)]
pub struct AccessRules {
    /// Where it works, writable whole.
    pub directory: PathBuf,
    pub write: Vec<PathBuf>,
    pub read: Vec<PathBuf>,
    /// The Unix sockets it connects to.
    pub sockets: Vec<PathBuf>,
    /// Where nono asks whether a domain may be reached that is not listed, in the format of its
    /// webhook; without one it is refused.
    pub approval_socket: Option<PathBuf>,
    /// Neither read nor written.
    pub denied: Vec<PathBuf>,
    /// Not written.
    pub not_written: Vec<PathBuf>,
}

/// What changes in the environment of a process that runs in nono.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Variable {
    Set(String),
    Removed,
}

/// A process that runs in nono, ready to start.
#[derive(Debug)]
pub struct Confined {
    /// What to put in front of the command of the process.
    pub words: Vec<String>,
    /// To apply before anything is started, so that no program gets a login.
    pub variables: Vec<(String, Variable)>,
    /// To keep until the process said something or ended: nono has read them then.
    pub logins: LoginFiles,
}

/// nono as it is on this machine, with the profile that applies.
#[derive(Clone, Debug)]
pub struct Nono {
    machine: Machine,
    program: PathBuf,
    config: NonoConfig,
    profile: Profile,
}

/// By what a nono that was tried out is known to be the same: another program, config, profile or
/// wf makes another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    program: PathBuf,
    changed: Option<SystemTime>,
    length: u64,
    rules: blake3::Hash,
}

impl Nono {
    /// Finds nono and reads the profile `chosen`. A profile that wf does not take fails here, but
    /// for what only shows with the paths of a process.
    pub fn find(
        machine: &Machine,
        config: NonoConfig,
        chosen: &ChosenProfile,
    ) -> Result<Self, NonoError> {
        let program = machine
            .find_program("nono")
            .ok_or(NonoError::NotInstalled)?;
        let profile = Profile::read(machine, chosen)?;
        let nono = Self {
            machine: machine.clone(),
            program,
            config,
            profile,
        };
        nono.profile.check_logins(&nono.login_hosts())?;
        nono.profile.hooks(&nono.machine)?;
        Ok(nono)
    }

    /// Runs nono to ask for its version, and fails for one that is too old.
    pub fn version(&self) -> Result<Version, NonoError> {
        version_of(&self.program)
    }

    pub fn fingerprint(&self) -> Result<Fingerprint, NonoError> {
        let real = machine::resolved(&self.program);
        let metadata = std::fs::metadata(&real).map_err(NonoError::io(&real))?;
        Ok(Fingerprint {
            program: real,
            changed: metadata.modified().ok(),
            length: metadata.len(),
            rules: self.rules_hash(Isolation::Shared)?,
        })
    }

    /// What the result of a command in this sandbox depends on, besides the command.
    pub fn key(&self, version: &Version, isolation: Isolation) -> Result<[u8; 32], NonoError> {
        let mut key = blake3::Hasher::new();
        key.update(self.rules_hash(isolation)?.as_bytes());
        key.update(version.to_string().as_bytes());
        Ok(*key.finalize().as_bytes())
    }

    /// The words that run a process in nono, for which the profile is written to `profile_file`.
    /// `variable` gives the values its environment is to have.
    pub fn confine(
        &self,
        isolation: Isolation,
        access: &AccessRules,
        profile_file: &Path,
        variable: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Confined, NonoError> {
        self.machine.make_temporary()?;
        let access = self.with_own(access)?;
        self.check(&access)?;
        let mut logins = LoginFiles::new(&self.machine);
        let mut variables = vec![(
            "TMPDIR".to_string(),
            Variable::Set(self.machine.temporary.to_string_lossy().into_owned()),
        )];
        let routes = self.routes(
            variable,
            &mut |variable, value| logins.add(variable, value),
            &mut variables,
        )?;
        let hooks = self.session_hooks(&mut logins)?;
        let profile = self.write(isolation, &access, routes, &hooks)?;
        if let Some(parent) = profile_file.parent() {
            std::fs::create_dir_all(parent).map_err(NonoError::io(parent))?;
        }
        std::fs::write(profile_file, format!("{profile:#}\n"))
            .map_err(NonoError::io(profile_file))?;

        let mut words = vec![self.program.to_string_lossy().into_owned()];
        words.extend(
            [
                "run",
                "--no-approval-view",
                "--silent",
                "--no-diagnostics",
                "--no-audit",
            ]
            .map(String::from),
        );
        if self.config.gpu {
            // nono wants it here as well as in the profile.
            words.push("--allow-gpu".to_string());
        }
        words.push("--profile".to_string());
        words.push(profile_file.to_string_lossy().into_owned());
        words.push("--".to_string());
        Ok(Confined {
            words,
            variables,
            logins,
        })
    }

    /// `access` with what nono itself must keep from agents, with links resolved and without what
    /// is not there.
    fn with_own(&self, access: &AccessRules) -> Result<AccessRules, NonoError> {
        let there = |paths: &[PathBuf]| -> Vec<PathBuf> {
            paths
                .iter()
                .filter_map(|path| path.canonicalize().ok())
                .collect()
        };
        let hooks = self.profile.hooks(&self.machine)?;
        // Neither its config, its program nor what it runs outside the sandbox.
        let own = [self.machine.nono_config(), self.program.clone()]
            .into_iter()
            .chain(
                [hooks.before, hooks.after]
                    .into_iter()
                    .flatten()
                    .map(|hook| hook.script.into()),
            );
        let logins = self.uses_logins().then(|| logins::directory(&self.machine));
        Ok(AccessRules {
            directory: machine::resolved(&access.directory),
            write: there(&access.write),
            read: there(&access.read),
            sockets: access
                .sockets
                .iter()
                .map(|path| machine::resolved(path))
                .collect(),
            approval_socket: access.approval_socket.as_deref().map(machine::resolved),
            denied: as_written_and_resolved(access.denied.iter().cloned().chain(logins)),
            not_written: as_written_and_resolved(access.not_written.iter().cloned().chain(own)),
        })
    }

    /// Fails for what would undo what is kept from agents: they can move a directory they write, and
    /// what is denied in it to where it is not. And nono denies reading and writing together, so
    /// what agents may read but never write has to stay out of what they may write.
    fn check(&self, access: &AccessRules) -> Result<(), NonoError> {
        fn refuse_in<'a>(
            writable: &Path,
            kept: impl IntoIterator<Item = &'a PathBuf>,
        ) -> Result<(), NonoError> {
            match kept.into_iter().find(|path| machine::touch(writable, path)) {
                Some(path) => Err(NonoError::Unprotected {
                    path: path.clone(),
                    writable: writable.to_path_buf(),
                }),
                None => Ok(()),
            }
        }
        for writable in std::iter::once(&access.directory).chain(&access.write) {
            refuse_in(writable, access.denied.iter().chain(&access.not_written))?;
        }
        // Whoever keeps their config there, as a workforce for a try does, keeps nothing from
        // agents; but what nono runs outside the sandbox must not come from them.
        let hooks = self.profile.hooks(&self.machine)?;
        let hooks = [hooks.before, hooks.after].into_iter().flatten();
        let scripts = as_written_and_resolved(hooks.map(|hook| hook.script.into()));
        for temporary in as_written_and_resolved([self.machine.temporary.clone()]) {
            refuse_in(&temporary, &scripts)?;
        }
        self.profile.check(
            &self.machine,
            &Protected {
                denied: &access.denied,
                not_written: &access.not_written,
            },
            &access.directory,
        )
    }

    fn uses_logins(&self) -> bool {
        self.config.login_proxy || !self.profile.credentials().is_empty()
    }

    /// The hosts wf has a login for itself.
    fn login_hosts(&self) -> Vec<&'static str> {
        if self.config.login_proxy {
            logins::LOGINS.iter().map(|login| login.host).collect()
        } else {
            Vec::new()
        }
    }
}

/// The version of the nono on `machine` if it is newer than any wf was tested with; none also where
/// it cannot be told, as a session then fails for it.
pub fn untested_version(machine: &Machine) -> Option<Version> {
    let program = machine.find_program("nono")?;
    version_of(&program).ok().filter(is_untested)
}

/// Whether wf was not tested with this version.
pub fn is_untested(version: &Version) -> bool {
    *version > TESTED
}

/// What the principal is told of a version wf was not tested with.
pub fn untested_note(version: &Version) -> String {
    format!("wf was not tested with nono {version}, only up to {TESTED}")
}

fn version_of(program: &Path) -> Result<Version, NonoError> {
    // Without what else the environment holds, such as a login, which others could read there.
    let kept = ["HOME", "PATH"].map(|name| (name, std::env::var_os(name).unwrap_or_default()));
    let output = std::process::Command::new(program)
        .arg("--version")
        .env_clear()
        .envs(kept)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(NonoError::io(program))?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let version = said
        .strip_prefix("nono ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|version| Version::parse(version).ok())
        .ok_or_else(|| NonoError::NoVersion {
            program: program.to_path_buf(),
            said: said.clone(),
        })?;
    if version < REQUIRED {
        return Err(NonoError::TooOld(version));
    }
    Ok(version)
}
