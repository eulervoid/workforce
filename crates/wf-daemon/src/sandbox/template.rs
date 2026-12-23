//! The sandbox commands wf brings along, as scripts for the principal to keep and edit.

use std::path::{Path, PathBuf};

/// A script `wf sandbox init` writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Template {
    #[default]
    Nono,
    Fence,
}

impl Template {
    pub fn name(self) -> &'static str {
        match self {
            Template::Nono => "nono",
            Template::Fence => "fence",
        }
    }

    pub fn script(self) -> &'static str {
        match self {
            Template::Nono => include_str!("templates/nono"),
            Template::Fence => include_str!("templates/fence"),
        }
    }

    /// Where its script goes for the machine config at `machine_config`: in a directory beside it,
    /// which agents can neither read nor write.
    pub fn path(self, machine_config: &Path) -> PathBuf {
        machine_config.with_file_name("sandbox").join(self.name())
    }
}
