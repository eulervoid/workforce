//! `wf blame`: why a line of code is there, or where a commit came from.

use std::path::Path;

use super::emit_paged;
use crate::cli::Blamed;
use crate::interactive::Mode;
use crate::render;
use crate::workspace::Workspace;

pub(super) fn blame(
    json: bool,
    mode: Mode,
    workspace: &Workspace,
    cwd: &Path,
    blamed: &Blamed,
) -> anyhow::Result<()> {
    match blamed {
        Blamed::Line(at) => emit_paged(
            json,
            mode,
            &crate::blame::blame(workspace, cwd, at)?,
            render::blame,
        ),
        Blamed::Commit(revision) => emit_paged(
            json,
            mode,
            &crate::blame::blame_commit(workspace, cwd, revision)?,
            render::commit_origin,
        ),
    }
}
