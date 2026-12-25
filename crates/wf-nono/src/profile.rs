//! The principal's nono profiles: what agents may reach on top of what wf allows.
//!
//! wf reads them itself and hands nono one profile without `extends`, so that nothing gets past
//! what wf denies: nono would merge a profile after wf's own, `platform_overrides` last, and
//! `nono profile show` leaves keys out. Only the keys here are taken, and every other one is
//! refused by its name, also one that a later nono adds.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use url::Url;

use crate::machine::{Machine, touch};
use crate::{ChosenProfile, NonoError, ProfileName};

/// As many as nono follows.
const MAX_DEPTH: usize = 10;

/// The name nono's own base profile has. wf writes out what that allows itself, so it is empty here
/// unless the principal has a profile of that name.
pub(crate) const DEFAULT: &str = "default";

/// A profile with those it extends, the one that is extended first.
#[derive(Clone, Debug)]
pub(crate) struct Profile {
    pub layers: Vec<Layer>,
}

/// What one file says.
#[derive(Clone, Debug)]
pub(crate) struct Layer {
    pub file: PathBuf,
    pub content: Content,
}

/// The keys wf takes of a profile, in the format of nono.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Content {
    #[serde(rename = "$schema")]
    _schema: serde::de::IgnoredAny,
    #[serde(rename = "meta")]
    _meta: serde::de::IgnoredAny,
    extends: Extends,
    pub groups: Groups,
    pub filesystem: BTreeMap<FilesystemKey, Vec<PathEntry>>,
    pub network: Network,
    pub session_hooks: SessionHooks,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged, expecting = "the name of a profile, or a list of them")]
enum Extends {
    One(String),
    Several(Vec<String>),
    /// As nono writes a profile that extends none.
    None(()),
}

impl Default for Extends {
    fn default() -> Self {
        Self::None(())
    }
}

impl Extends {
    fn names(&self) -> &[String] {
        match self {
            Self::One(name) => std::slice::from_ref(name),
            Self::Several(names) => names,
            Self::None(()) => &[],
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Groups {
    pub include: Vec<GroupEntry>,
    pub exclude: Vec<GroupEntry>,
}

/// An entry that counts everywhere, or where its `when` says. nono decides on that: wf hands it on,
/// and compares the entry with what it denies as if it counted.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged, expecting = "a name, or `{\"name\": ..., \"when\": ...}`")]
pub(crate) enum GroupEntry {
    Always(String),
    When(ConditionalGroup),
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConditionalGroup {
    name: String,
    when: Value,
}

/// As [`GroupEntry`], of a path.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged, expecting = "a path, or `{\"path\": ..., \"when\": ...}`")]
pub(crate) enum PathEntry {
    Always(String),
    When(ConditionalPath),
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConditionalPath {
    path: String,
    when: Value,
}

impl PathEntry {
    fn text(&self) -> &str {
        match self {
            Self::Always(path) => path,
            Self::When(conditional) => &conditional.path,
        }
    }

    fn with_path(&self, path: &Path) -> Self {
        let path = path.to_string_lossy().into_owned();
        match self {
            Self::Always(_) => Self::Always(path),
            Self::When(ConditionalPath { when, .. }) => Self::When(ConditionalPath {
                path,
                when: when.clone(),
            }),
        }
    }
}

/// The lists of paths under `filesystem`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FilesystemKey {
    Allow,
    Read,
    Write,
    AllowFile,
    ReadFile,
    WriteFile,
    UnixSocket,
    UnixSocketBind,
    UnixSocketDir,
    UnixSocketDirBind,
    UnixSocketSubtree,
    UnixSocketSubtreeBind,
    Deny,
    BypassProtection,
    SuppressSavePrompt,
}

/// What an entry of a list does to what wf denies.
enum Effect {
    /// Lets agents write there.
    Writes,
    /// Takes the protection of nono, and with it what wf denies, away.
    Bypasses,
    /// Nothing: what wf denies wins over what it lets agents read.
    Harmless,
}

impl FilesystemKey {
    pub(crate) const ALL: [Self; 15] = [
        Self::Allow,
        Self::Read,
        Self::Write,
        Self::AllowFile,
        Self::ReadFile,
        Self::WriteFile,
        Self::UnixSocket,
        Self::UnixSocketBind,
        Self::UnixSocketDir,
        Self::UnixSocketDirBind,
        Self::UnixSocketSubtree,
        Self::UnixSocketSubtreeBind,
        Self::Deny,
        Self::BypassProtection,
        Self::SuppressSavePrompt,
    ];

    fn effect(self) -> Effect {
        match self {
            Self::Allow
            | Self::Write
            | Self::AllowFile
            | Self::WriteFile
            | Self::UnixSocketBind
            | Self::UnixSocketDirBind
            | Self::UnixSocketSubtreeBind => Effect::Writes,
            Self::BypassProtection => Effect::Bypasses,
            Self::Read
            | Self::ReadFile
            | Self::UnixSocket
            | Self::UnixSocketDir
            | Self::UnixSocketSubtree
            | Self::Deny
            | Self::SuppressSavePrompt => Effect::Harmless,
        }
    }

    /// As a profile has it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Read => "read",
            Self::Write => "write",
            Self::AllowFile => "allow_file",
            Self::ReadFile => "read_file",
            Self::WriteFile => "write_file",
            Self::UnixSocket => "unix_socket",
            Self::UnixSocketBind => "unix_socket_bind",
            Self::UnixSocketDir => "unix_socket_dir",
            Self::UnixSocketDirBind => "unix_socket_dir_bind",
            Self::UnixSocketSubtree => "unix_socket_subtree",
            Self::UnixSocketSubtreeBind => "unix_socket_subtree_bind",
            Self::Deny => "deny",
            Self::BypassProtection => "bypass_protection",
            Self::SuppressSavePrompt => "suppress_save_prompt",
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Network {
    pub allow_domain: Vec<AllowedDomain>,
    pub deny_domain: Vec<String>,
    pub open_port: Vec<u16>,
    pub open_port_range: Vec<[u16; 2]>,
    pub listen_port: Vec<u16>,
    pub listen_port_range: Vec<[u16; 2]>,
    pub connect_port: Vec<u16>,
    /// An empty list turns off those of the profiles this one extends.
    pub credentials: Option<Vec<String>>,
    pub custom_credentials: BTreeMap<String, Credential>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(
    untagged,
    expecting = "a domain, or `{\"domain\": ...}` with `endpoints` or `endpoint_policy`"
)]
pub(crate) enum AllowedDomain {
    Whole(String),
    /// Only some requests to it.
    Parts(DomainParts),
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DomainParts {
    domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoints: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint_policy: Option<Value>,
}

impl AllowedDomain {
    pub(crate) fn domain(&self) -> &str {
        match self {
            Self::Whole(domain) => domain,
            Self::Parts(parts) => &parts.domain,
        }
    }
}

/// A login the proxy of nono puts into requests, as nono describes it.
#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "Map<String, Value>")]
pub(crate) struct Credential {
    pub fields: Map<String, Value>,
    pub host: String,
}

/// The keys of a credential of nono 0.84.0.
const CREDENTIAL_KEYS: &[&str] = &[
    "upstream",
    "credential_key",
    "redeem_phantoms",
    "auth",
    "inject_mode",
    "inject_header",
    "credential_format",
    "path_pattern",
    "path_replacement",
    "query_param_name",
    "proxy",
    "env_var",
    "phantom_format",
    "endpoint_rules",
    "endpoint_policy",
    "tls_ca",
    "tls_client_cert",
    "tls_client_key",
    "aws_auth",
    "spiffe",
    "rate_limit",
];

impl TryFrom<Map<String, Value>> for Credential {
    type Error = String;

    fn try_from(fields: Map<String, Value>) -> Result<Self, String> {
        if let Some(unknown) = fields
            .keys()
            .find(|key| !CREDENTIAL_KEYS.contains(&key.as_str()))
        {
            return Err(format!("unknown field `{unknown}`"));
        }
        let upstream = fields
            .get("upstream")
            .and_then(Value::as_str)
            .ok_or("`upstream` is missing")?;
        let host = Url::parse(upstream)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .ok_or_else(|| format!("`upstream` is `{upstream}`, which is not a URL"))?;
        Ok(Self { fields, host })
    }
}

impl Credential {
    /// The variable its login is in, when nono is to take it from its environment.
    pub(crate) fn variable(&self) -> Option<&str> {
        self.fields
            .get("credential_key")?
            .as_str()?
            .strip_prefix("env://")
    }
}

/// Programs of the principal's that nono runs outside the sandbox.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct SessionHooks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<SessionHook>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<SessionHook>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionHook {
    pub script: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
}

/// What no profile may open, as written and as resolved.
pub(crate) struct Protected<'a> {
    /// Neither read nor written.
    pub denied: &'a [PathBuf],
    /// Not written.
    pub not_written: &'a [PathBuf],
}

impl Profile {
    /// Reads the profile `chosen` and those it extends.
    pub(crate) fn read(machine: &Machine, chosen: &ChosenProfile) -> Result<Self, NonoError> {
        let name = match chosen {
            ChosenProfile::Default => DEFAULT,
            ChosenProfile::Named { name, .. } => name.as_str(),
        };
        let mut layers = Vec::new();
        match (find(machine, name, None), chosen) {
            (Ok(file), _) => add(machine, file, &mut Vec::new(), &mut layers)?,
            (Err(file), ChosenProfile::Named { name, by }) if name.as_str() != DEFAULT => {
                return Err(NonoError::NoProfile {
                    name: name.to_string(),
                    named_by: by.clone(),
                    file,
                });
            }
            // Nobody has to have one.
            (Err(_), ChosenProfile::Default | ChosenProfile::Named { .. }) => {}
        }
        Ok(Self { layers })
    }

    /// What nono runs outside the sandbox, with absolute paths. As nono merges them, the last one of
    /// each kind counts.
    pub(crate) fn hooks(&self, machine: &Machine) -> Result<SessionHooks, NonoError> {
        let mut hooks = SessionHooks::default();
        for layer in &self.layers {
            let SessionHooks { before, after } = &layer.content.session_hooks;
            if let Some(hook) = before {
                hooks.before = Some(layer.hook(machine, "before", hook)?);
            }
            if let Some(hook) = after {
                hooks.after = Some(layer.hook(machine, "after", hook)?);
            }
        }
        Ok(hooks)
    }

    /// Fails for the first thing that would undo what wf denies, for a process that works in
    /// `directory`.
    pub(crate) fn check(
        &self,
        machine: &Machine,
        protected: &Protected<'_>,
        directory: &Path,
    ) -> Result<(), NonoError> {
        for layer in &self.layers {
            for (key, entries) in &layer.content.filesystem {
                for entry in entries {
                    layer.check_path(machine, protected, directory, *key, entry)?;
                }
            }
        }
        Ok(())
    }

    /// Fails for a login that wf cannot keep from agents, or whose host is one of `hosts`, which wf
    /// has a login for itself.
    pub(crate) fn check_logins(&self, hosts: &[&str]) -> Result<(), NonoError> {
        let mut defined: Vec<&str> = Vec::new();
        for layer in &self.layers {
            let network = &layer.content.network;
            for (name, credential) in &network.custom_credentials {
                if hosts.contains(&credential.host.as_str()) {
                    return Err(layer.refused(
                        &format!("network.custom_credentials.{name}"),
                        format!(
                            "wf has a login for {} already, and nono puts in only one: set its \
                             variable, or `login_proxy = false` under `[sandbox]`",
                            credential.host
                        ),
                    ));
                }
                defined.push(name);
            }
            for name in network.credentials.iter().flatten() {
                if !defined.contains(&name.as_str()) {
                    return Err(layer.refused(
                        "network.credentials",
                        format!(
                            "`{name}` is not in `custom_credentials`: nono would take its login from \
                             an environment that agents can read on macOS"
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The entries of `key` in all layers, with their paths expanded for `directory`.
    pub(crate) fn paths(
        &self,
        machine: &Machine,
        key: FilesystemKey,
        directory: &Path,
    ) -> Result<Vec<PathEntry>, NonoError> {
        let mut paths = Vec::new();
        for layer in &self.layers {
            for entry in layer.content.filesystem.get(&key).into_iter().flatten() {
                let path = layer.expand(machine, key, entry, directory)?;
                paths.push(entry.with_path(&path));
            }
        }
        Ok(paths)
    }

    /// The logins that are turned on, by name.
    pub(crate) fn credentials(&self) -> BTreeMap<&str, &Credential> {
        let mut names: Vec<&str> = Vec::new();
        let mut defined: BTreeMap<&str, &Credential> = BTreeMap::new();
        for layer in &self.layers {
            let network = &layer.content.network;
            defined.extend(
                network
                    .custom_credentials
                    .iter()
                    .map(|(name, credential)| (name.as_str(), credential)),
            );
            match network.credentials.as_deref() {
                Some([]) => names.clear(),
                Some(more) => names.extend(more.iter().map(String::as_str)),
                None => {}
            }
        }
        defined.retain(|name, _| names.contains(name));
        defined
    }
}

impl Layer {
    fn refused(&self, key: &str, why: String) -> NonoError {
        NonoError::Refused {
            file: self.file.clone(),
            key: key.to_string(),
            why,
        }
    }

    fn refused_path(&self, key: FilesystemKey, why: String) -> NonoError {
        self.refused(&format!("filesystem.{}", key.name()), why)
    }

    fn hook(
        &self,
        machine: &Machine,
        kind: &str,
        hook: &SessionHook,
    ) -> Result<SessionHook, NonoError> {
        let refused = || {
            self.refused(
                &format!("session_hooks.{kind}.script"),
                format!(
                    "`{}` runs outside the sandbox: write it as an absolute path without `..`, \
                     outside of `$WORKDIR`, which agents write",
                    hook.script
                ),
            )
        };
        if hook.script.contains("$WORKDIR") {
            return Err(refused());
        }
        let script = machine
            .expand(&hook.script, Path::new("/"))
            .map_err(|_| refused())?;
        Ok(SessionHook {
            script: script.to_string_lossy().into_owned(),
            timeout_secs: hook.timeout_secs,
        })
    }

    fn expand(
        &self,
        machine: &Machine,
        key: FilesystemKey,
        entry: &PathEntry,
        directory: &Path,
    ) -> Result<PathBuf, NonoError> {
        machine
            .expand(entry.text(), directory)
            .map_err(|why| self.refused_path(key, why))
    }

    fn check_path(
        &self,
        machine: &Machine,
        protected: &Protected<'_>,
        directory: &Path,
        key: FilesystemKey,
        entry: &PathEntry,
    ) -> Result<(), NonoError> {
        let written = self.expand(machine, key, entry, directory)?;
        let mut paths = vec![written.clone()];
        // To make a socket that is not there, nono lets agents write its whole directory.
        if key == FilesystemKey::UnixSocketBind && !written.exists() {
            paths.extend(written.parent().map(Path::to_path_buf));
        }
        let paths = crate::machine::as_written_and_resolved(paths);
        let touched = |denied: &[PathBuf]| {
            denied
                .iter()
                .find(|denied| paths.iter().any(|path| touch(path, denied)))
                .cloned()
        };
        match key.effect() {
            Effect::Writes => match touched(protected.not_written) {
                Some(denied) => Err(self.refused_path(
                    key,
                    format!(
                        "`{}` lets agents write {}, which they must not",
                        entry.text(),
                        denied.display()
                    ),
                )),
                None => Ok(()),
            },
            Effect::Bypasses => {
                match touched(protected.denied).or_else(|| touched(protected.not_written)) {
                    Some(denied) => Err(self.refused_path(
                        key,
                        format!(
                            "`{}` takes the protection of {} away, which wf denies agents",
                            entry.text(),
                            denied.display()
                        ),
                    )),
                    None => Ok(()),
                }
            }
            Effect::Harmless => Ok(()),
        }
    }
}

/// The file of the profile `name` that `extended_by` extends, or where it would be: as nono looks
/// for it, `.jsonc` first and not the file that extends it.
fn find(machine: &Machine, name: &str, extended_by: Option<&Path>) -> Result<PathBuf, PathBuf> {
    let profiles = machine.nono_config().join("profiles");
    let file = |extension: &str| profiles.join(format!("{name}.{extension}"));
    [file("jsonc"), file("json")]
        .into_iter()
        .find(|file| file.exists() && Some(crate::machine::resolved(file).as_path()) != extended_by)
        .ok_or_else(|| file("json"))
}

/// Adds what the profile in `file` extends to `layers`, and then itself. `extending` are the files
/// that led to it.
fn add(
    machine: &Machine,
    file: PathBuf,
    extending: &mut Vec<PathBuf>,
    layers: &mut Vec<Layer>,
) -> Result<(), NonoError> {
    let real = crate::machine::resolved(&file);
    let text = std::fs::read_to_string(&file).map_err(NonoError::io(&file))?;
    let layer = Layer {
        content: parse(&text).map_err(|problem| NonoError::Profile {
            file: file.clone(),
            problem,
        })?,
        file,
    };
    if extending.contains(&real) || extending.len() >= MAX_DEPTH {
        return Err(layer.refused(
            "extends",
            "the profiles extend each other in a circle, or too many times".to_string(),
        ));
    }
    extending.push(real.clone());
    for name in layer.content.extends.names() {
        let Ok(name) = ProfileName::try_from(name.clone()) else {
            return Err(layer.refused(
                "extends",
                format!(
                    "`{name}` is not one of your own profiles: wf takes only those and `default`"
                ),
            ));
        };
        match find(machine, name.as_str(), Some(&real)) {
            Ok(base) => add(machine, base, extending, layers)?,
            Err(_) if name.as_str() == DEFAULT => {}
            Err(missing) => {
                return Err(layer.refused(
                    "extends",
                    format!(
                        "there is no profile `{name}`, looked for at {}",
                        missing.display()
                    ),
                ));
            }
        }
    }
    extending.pop();
    layers.push(layer);
    Ok(())
}

/// What the text of a profile says, or its line and what is wrong there, or the key.
fn parse(text: &str) -> Result<Content, String> {
    let options = jsonc_parser::ParseOptions {
        allow_comments: true,
        allow_trailing_commas: true,
        ..Default::default()
    };
    let value: Value =
        jsonc_parser::parse_to_serde_value(text, &options).map_err(|error| error.to_string())?;
    serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        match path.as_str() {
            "." => error.into_inner().to_string(),
            path => format!("{path}: {}", error.inner()),
        }
    })
}
