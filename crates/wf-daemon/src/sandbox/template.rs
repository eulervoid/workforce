//! The sandbox command wf brings along, as a script for the principal to keep and edit.

use std::path::{Path, PathBuf};

/// The script `wf sandbox init` writes, which confines agents with nono (https://nono.sh).
pub const TEMPLATE: &str = include_str!("templates/nono");

/// Where the script goes for the machine config at `machine_config`: in a directory beside it,
/// which agents can neither read nor write.
pub fn template_path(machine_config: &Path) -> PathBuf {
    machine_config.with_file_name("sandbox").join("nono")
}
