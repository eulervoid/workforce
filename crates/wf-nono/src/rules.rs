//! The one profile nono is given: what wf allows and denies, with what the principal's profile adds.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::logins::{self, LOGINS, LoginFiles};
use crate::profile::{AllowedDomain, FilesystemKey, PathEntry, SessionHook, SessionHooks};
use crate::{AccessRules, Isolation, Nono, NonoError, Variable};

/// What agents reach over the network without asking.
const ALLOWED_DOMAINS: &[&str] = &[
    // Model APIs
    "*.anthropic.com",
    "api.openai.com",
    "chatgpt.com",
    "generativelanguage.googleapis.com",
    "api.mistral.ai",
    "openrouter.ai",
    "opencode.ai",
    "api.opencode.ai",
    "models.dev",
    "api.githubcopilot.com",
    "*.githubcopilot.com",
    // Git hosts
    "github.com",
    "api.github.com",
    "raw.githubusercontent.com",
    "codeload.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "gitlab.com",
    // Package registries
    "registry.npmjs.org",
    "*.npmjs.org",
    "registry.yarnpkg.com",
    "pypi.org",
    "files.pythonhosted.org",
    "crates.io",
    "static.crates.io",
    "index.crates.io",
    "proxy.golang.org",
    "sum.golang.org",
    "formulae.brew.sh",
];

/// What harnesses report to.
const DENIED_DOMAINS: &[&str] = &["statsig.anthropic.com", "*.sentry.io"];

/// What compilers and language runtimes read.
const GROUPS: &[&str] = &[
    "bun_runtime",
    "git_config",
    "go_runtime",
    "nix_runtime",
    "node_runtime",
    "python_runtime",
    "rust_runtime",
];

/// The git config of the machine, which nono's `git_config` leaves out: git does nothing when it is
/// there and cannot be read.
const SYSTEM_GIT_CONFIG: &str = "/etc/gitconfig";

/// They only refuse to start a command such as `npm` or `cp` directly, as a check may.
const EXCLUDED_GROUPS: &[&str] = &[
    "dangerous_commands",
    "dangerous_commands_linux",
    "dangerous_commands_macos",
];

/// How long an agent waits for the answer whether it may reach a domain: as long as its client does
/// for a connection, so not longer than programs commonly do.
const APPROVAL_TIMEOUT_SECS: u32 = 10;

/// The logins nono puts into requests, by the name of their route.
pub(crate) type Routes = Map<String, Value>;

/// Puts the value of a variable where nono reads it.
type Store<'a> = dyn FnMut(&str, &str) -> Result<PathBuf, NonoError> + 'a;

impl Nono {
    /// The logins that are set, as `variable` says, each given to `store`. What becomes of their
    /// variables is added to `variables`.
    pub(crate) fn routes(
        &self,
        variable: &dyn Fn(&str) -> Option<String>,
        store: &mut Store<'_>,
        variables: &mut Vec<(String, Variable)>,
    ) -> Result<Routes, NonoError> {
        let mut routes = Routes::new();
        let mut hosts: Vec<&str> = Vec::new();
        let set = |name: &str| variable(name).filter(|value| !value.is_empty());
        let logins = LOGINS.iter().filter(|_| self.config.login_proxy);
        for login in logins {
            let Some(value) = set(login.variable) else {
                continue;
            };
            let name = login.variable.to_string();
            if hosts.contains(&login.host) {
                variables.push((name, logins::placeholder()));
            } else {
                hosts.push(login.host);
                let file = store(login.variable, &value)?;
                variables.push((name, Variable::Removed));
                routes.insert(login.route(), login.credential(&file));
            }
        }
        for (name, credential) in self.profile.credentials() {
            let mut fields = credential.fields.clone();
            // nono takes the variable from an `env://`, and needs it said for a file.
            if let Some(from) = credential.variable() {
                fields.entry("env_var").or_insert_with(|| json!(from));
            }
            for value in fields.values_mut() {
                move_to_files(value, &set, store, variables)?;
            }
            routes.insert(name.to_string(), Value::Object(fields));
        }
        Ok(routes)
    }

    /// What nono runs outside the sandbox: before the agent what removes the files of `logins`, and
    /// then the principal's.
    pub(crate) fn session_hooks(&self, logins: &mut LoginFiles) -> Result<SessionHooks, NonoError> {
        let mut hooks = self.profile.hooks(&self.machine)?;
        if !logins.is_empty() {
            let theirs = hooks.before.take();
            let script = logins.removing_hook(
                &self.machine,
                theirs.as_ref().map(|hook| Path::new(&hook.script)),
            )?;
            hooks.before = Some(SessionHook {
                script: script.to_string_lossy().into_owned(),
                timeout_secs: theirs.and_then(|hook| hook.timeout_secs),
            });
        }
        Ok(hooks)
    }

    /// A hash of all that does not differ between two processes: the config, the profile and what wf
    /// itself allows.
    pub(crate) fn rules_hash(&self, isolation: Isolation) -> Result<blake3::Hash, NonoError> {
        let access = AccessRules {
            directory: PathBuf::from("/directory"),
            ..AccessRules::default()
        };
        let routes = self.routes(
            &|_| Some("set".to_string()),
            &mut |variable, _| Ok(Path::new("/logins").join(variable)),
            &mut Vec::new(),
        )?;
        let hooks = self.profile.hooks(&self.machine)?;
        let profile = self.write(isolation, &access, routes, &hooks)?;
        Ok(blake3::hash(profile.to_string().as_bytes()))
    }

    /// The profile for a process that needs `access`, whose paths exist, with links resolved.
    pub(crate) fn write(
        &self,
        isolation: Isolation,
        access: &AccessRules,
        routes: Routes,
        hooks: &SessionHooks,
    ) -> Result<Value, NonoError> {
        let mut profile = json!({
            "meta": {"name": "wf"},
            // As nono's own `default` has it, which is not extended, as the principal may have one of
            // that name.
            "security": {"signal_mode": "isolated"},
            "allow_gpu": self.config.gpu,
            "groups": self.groups(),
            "filesystem": self.filesystem(access)?,
            "network": self.network(isolation, access, routes),
        });
        if hooks.before.is_some() || hooks.after.is_some() {
            profile["session_hooks"] = json!(hooks);
        }
        if cfg!(target_os = "macos") {
            if self.config.local_udp {
                // nono has no key for these. With the open ports it lets agents listen on UDP
                // already.
                profile["unsafe_macos_seatbelt_rules"] = json!([
                    "(allow network-outbound (remote udp \"localhost:*\"))",
                    // Tells a program when the network changed, which QUIC libraries such as iroh
                    // watch.
                    "(allow system-socket (socket-domain AF_ROUTE))",
                ]);
            }
        } else {
            // Without it agents connect to every socket of the principal's, and through that of
            // systemd or Docker have anything run outside, such as a copy of the keys of wf.
            profile["linux"] = json!({"af_unix_mediation": "pathname"});
            match isolation {
                Isolation::Own => {
                    profile["linux"]["isolate"] =
                        json!({"network": true, "loopback": true, "ipc": true, "mounts": true});
                }
                Isolation::Shared => {}
            }
        }
        Ok(profile)
    }

    fn groups(&self) -> Value {
        let mut include: Vec<Value> = GROUPS.iter().map(|group| json!(group)).collect();
        let mut exclude: Vec<Value> = EXCLUDED_GROUPS.iter().map(|group| json!(group)).collect();
        for layer in &self.profile.layers {
            include.extend(
                layer
                    .content
                    .groups
                    .include
                    .iter()
                    .map(|group| json!(group)),
            );
            exclude.extend(
                layer
                    .content
                    .groups
                    .exclude
                    .iter()
                    .map(|group| json!(group)),
            );
        }
        json!({"include": include, "exclude": exclude})
    }

    fn filesystem(&self, access: &AccessRules) -> Result<Value, NonoError> {
        let mut filesystem = Map::new();
        for key in FilesystemKey::ALL {
            let mut entries = self.own_paths(key, access);
            entries.extend(
                self.profile
                    .paths(&self.machine, key, &access.directory)?
                    .iter()
                    .map(|entry| json!(entry)),
            );
            if !entries.is_empty() {
                filesystem.insert(key.name().to_string(), Value::Array(entries));
            }
        }
        Ok(Value::Object(filesystem))
    }

    /// What wf itself puts in the list `key`.
    fn own_paths(&self, key: FilesystemKey, access: &AccessRules) -> Vec<Value> {
        let linux = cfg!(target_os = "linux");
        let mut paths: Vec<PathBuf> = Vec::new();
        match key {
            FilesystemKey::Allow => {
                paths.extend([access.directory.clone(), self.machine.temporary.clone()]);
                paths.extend(access.write.iter().cloned());
                if linux {
                    // nono only lets temporary files be written, not read.
                    paths.push("/tmp".into());
                }
            }
            FilesystemKey::Read => {
                paths.extend(access.read.iter().cloned());
                if linux {
                    // The compiler and the linker of gcc.
                    paths.push("/usr/libexec".into());
                }
            }
            FilesystemKey::Deny => paths.extend(access.denied.iter().cloned()),
            FilesystemKey::UnixSocket => paths.extend(access.sockets.iter().cloned()),
            FilesystemKey::UnixSocketSubtreeBind => {
                paths.extend([access.directory.clone(), self.machine.temporary.clone()]);
            }
            FilesystemKey::UnixSocketDir => {
                if linux {
                    // Where programs look up users, as nono's own `default` allows.
                    paths.push("/run/systemd/userdb".into());
                }
            }
            FilesystemKey::ReadFile | FilesystemKey::BypassProtection => {
                if key == FilesystemKey::ReadFile {
                    paths.extend(Path::new(SYSTEM_GIT_CONFIG).canonicalize().ok());
                }
                if cfg!(target_os = "macos") && self.config.keychain {
                    paths.push(
                        self.machine
                            .home
                            .join("Library/Keychains/login.keychain-db"),
                    );
                }
            }
            FilesystemKey::Write
            | FilesystemKey::AllowFile
            | FilesystemKey::WriteFile
            | FilesystemKey::UnixSocketBind
            | FilesystemKey::UnixSocketDirBind
            | FilesystemKey::UnixSocketSubtree
            | FilesystemKey::SuppressSavePrompt => {}
        }
        paths
            .into_iter()
            .map(|path| json!(PathEntry::Always(path.to_string_lossy().into_owned())))
            .collect()
    }

    fn network(&self, isolation: Isolation, access: &AccessRules, routes: Routes) -> Value {
        let layers = || {
            self.profile
                .layers
                .iter()
                .map(|layer| &layer.content.network)
        };
        let theirs: Vec<&AllowedDomain> =
            layers().flat_map(|network| &network.allow_domain).collect();
        // One of the principal's may allow only some requests to a domain, which wf's would undo.
        let allowed: Vec<Value> = ALLOWED_DOMAINS
            .iter()
            .filter(|domain| !theirs.iter().any(|entry| entry.domain() == **domain))
            .map(|domain| json!(domain))
            .chain(theirs.iter().map(|entry| json!(entry)))
            .collect();
        let denied: Vec<&str> = DENIED_DOMAINS
            .iter()
            .copied()
            .chain(layers().flat_map(|network| network.deny_domain.iter().map(String::as_str)))
            .collect();

        // Every port of localhost, which tests serve on and connect to; on Linux nono has no word
        // for all of them, and in a localhost of their own agents need none.
        let open_port = cfg!(target_os = "macos").then_some(0);
        let open_port_range = match isolation {
            Isolation::Shared if cfg!(target_os = "linux") => Some([1024, 65535]),
            Isolation::Shared | Isolation::Own => None,
        };
        let open_port: Vec<u16> = open_port
            .into_iter()
            .chain(layers().flat_map(|network| network.open_port.clone()))
            .collect();
        let open_port_range: Vec<[u16; 2]> = open_port_range
            .into_iter()
            .chain(layers().flat_map(|network| network.open_port_range.clone()))
            .collect();
        let listen_port: Vec<u16> = layers()
            .flat_map(|network| network.listen_port.clone())
            .collect();
        let listen_port_range: Vec<[u16; 2]> = layers()
            .flat_map(|network| network.listen_port_range.clone())
            .collect();
        let connect_port: Vec<u16> = layers()
            .flat_map(|network| network.connect_port.clone())
            .collect();

        let mut network = json!({
            "allow_domain": allowed,
            "deny_domain": denied,
            "credentials": routes.keys().collect::<Vec<_>>(),
            "custom_credentials": routes,
            "open_port": open_port,
            "open_port_range": open_port_range,
            "listen_port": listen_port,
            "listen_port_range": listen_port_range,
            "connect_port": connect_port,
        });
        if let Some(socket) = &access.approval_socket {
            network["approval_backends"] = json!({"wf": {
                "type": "webhook",
                "url": format!("unix://{}", socket.display()),
                "timeout_secs": APPROVAL_TIMEOUT_SECS,
            }});
            network["approval_defaults"] = json!({"backend": "wf"});
        }
        network
    }
}

/// Replaces every `env://` in `value` whose variable is set by a file with what it holds, so that
/// the variable can be taken out of the environment of nono.
fn move_to_files(
    value: &mut Value,
    set: &dyn Fn(&str) -> Option<String>,
    store: &mut Store<'_>,
    variables: &mut Vec<(String, Variable)>,
) -> Result<(), NonoError> {
    match value {
        Value::String(text) => {
            let Some(name) = text.strip_prefix("env://").map(str::to_string) else {
                return Ok(());
            };
            if let Some(login) = set(&name) {
                *text = logins::file_reference(&store(&name, &login)?);
                if !variables.iter().any(|(changed, _)| *changed == name) {
                    variables.push((name, Variable::Removed));
                }
            }
            Ok(())
        }
        Value::Array(values) => values
            .iter_mut()
            .try_for_each(|value| move_to_files(value, set, store, variables)),
        Value::Object(fields) => fields
            .values_mut()
            .try_for_each(|value| move_to_files(value, set, store, variables)),
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}
