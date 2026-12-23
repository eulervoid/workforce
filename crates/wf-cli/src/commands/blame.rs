//! `wf blame`: why a line of code is there.

use std::path::Path;

use super::emit_paged;
use crate::cli::FileLine;
use crate::interactive::Mode;
use crate::render;
use crate::workspace::Workspace;

pub(super) fn blame(
    json: bool,
    mode: Mode,
    workspace: &Workspace,
    cwd: &Path,
    at: &FileLine,
) -> anyhow::Result<()> {
    emit_paged(
        json,
        mode,
        &crate::blame::blame(workspace, cwd, at)?,
        render::blame,
    )
}
