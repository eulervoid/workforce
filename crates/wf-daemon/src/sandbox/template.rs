//! The sandbox command wf brings along, as a script for the principal to keep and edit.

use std::path::{Path, PathBuf};

/// A script `wf sandbox init` can write, which confines agents with nono (https://nono.sh). All come
/// from one template and differ only in a switch at its start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxPreset {
    /// Agents see a placeholder of their logins, and the proxy of nono puts in the real value.
    NonoLoginProxy,
    /// Agents see the real value of their logins.
    Nono,
}

/// With the switch of [`SandboxPreset::NonoLoginProxy`].
const TEMPLATE: &str = include_str!("templates/nono");

impl SandboxPreset {
    pub const ALL: [Self; 2] = [Self::NonoLoginProxy, Self::Nono];

    pub fn name(self) -> &'static str {
        match self {
            Self::NonoLoginProxy => "nono-login-proxy",
            Self::Nono => "nono",
        }
    }

    pub fn script(self) -> String {
        match self {
            Self::NonoLoginProxy => TEMPLATE.to_string(),
            Self::Nono => TEMPLATE.replacen("\nlogin_proxy=yes\n", "\nlogin_proxy=no\n", 1),
        }
    }
}

/// Where the script goes for the machine config at `machine_config`: in a directory beside it,
/// which agents can neither read nor write.
pub fn template_path(machine_config: &Path) -> PathBuf {
    machine_config.with_file_name("sandbox").join("nono")
}
