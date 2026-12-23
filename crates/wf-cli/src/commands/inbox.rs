//! `wf inbox` and `wf inbox read`.

use anyhow::anyhow;
use serde::Serialize;
use wf_core::id::{HashId, ItemId};
use wf_core::inbox::Unread;

use super::emit;
use crate::render;
use crate::view;
use crate::workspace::Workspace;

pub(super) fn inbox(json: bool, workspace: &Workspace) -> anyhow::Result<()> {
    let views = view::inbox_views(
        workspace.state(),
        workspace.device_key(),
        view::DaemonKept {
            held: &workspace.held_permissions()?,
            machine_faults: &workspace.machine_faults()?,
            merges: &workspace.merges()?,
        },
    );
    emit(json, &views, |views| render::inbox(views))
}

#[derive(Serialize)]
struct MarkedRead {
    message: String,
    /// The events that mark the items read, in the order of `items`: two for a draft that also
    /// had mentions waiting.
    events: Vec<String>,
    items: Vec<String>,
}

/// Marks what waits on each of `items` read. Every item is checked before anything is written, so
/// one with nothing to mark leaves the others as they were.
pub(super) fn inbox_read(
    json: bool,
    workspace: &mut Workspace,
    items: &[String],
) -> anyhow::Result<()> {
    let mut waiting: Vec<(ItemId, Unread)> = Vec::new();
    for prefix in items {
        let item = workspace.resolve_item(prefix)?;
        if waiting.iter().any(|(listed, _)| *listed == item) {
            continue;
        }
        let unread = workspace
            .state()
            .unread(item, workspace.principal())
            .ok_or_else(|| {
                anyhow!(
                    "no draft and no mention waits on #{}, so nothing was marked read",
                    item.short()
                )
            })?;
        waiting.push((item, unread));
    }
    let mut events = Vec::new();
    let mut messages = Vec::new();
    for (item, unread) in &waiting {
        let marks = workspace.mark_read(*item, *unread)?;
        events.extend(marks.iter().map(|event| event.id().to_string()));
        messages.push(crate::text::marked_read(*item, *unread));
    }
    emit(
        json,
        &MarkedRead {
            message: messages.join("\n"),
            events,
            items: waiting.iter().map(|(item, _)| item.to_base32()).collect(),
        },
        |marked| format!("{}\n", marked.message),
    )
}
