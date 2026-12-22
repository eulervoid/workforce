//! `wf comment`, `wf mentions` and `wf mentions read`.

use anyhow::{anyhow, bail};
use wf_core::event::{Change, CommentKind, Commented, EventBody, MentionsRead};
use wf_core::id::{BundleId, CommentId, HashId, ItemId, TaskId};
use wf_core::item::{Task, TaskEntry};
use wf_core::lifecycle::Finish;
use wf_core::refs::{self, Mention, Token};
use wf_core::remedy::Remedy;
use wf_core::session::SessionRole;

use super::task::{Scope, choose_task};
use super::{done, edit_in_editor, emit};
use crate::cli::*;
use crate::interactive::Mode;
use crate::render;
use crate::report::{advised, archived};
use crate::view::{self, MentionsView};
use crate::workspace::Workspace;

pub(super) fn comment(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: CommentArgs,
) -> anyhow::Result<()> {
    if let Some(prefix) = &args.item
        && let Some(bundle) = workspace.state().bundle_id(workspace.resolve_item(prefix)?)
    {
        return comment_on_bundle(json, mode, workspace, bundle, args);
    }
    let id = choose_task(workspace, mode, args.item.clone(), Scope::Any)?;
    let resolves = comments_to_resolve(workspace, id, &args)?;
    let mut text = args.text.join(" ");
    if args.edit || (text.is_empty() && resolves.is_empty() && mode == Mode::Interactive) {
        text = edit_in_editor(&text, ".md")?;
    }
    let text = text.trim();
    if text.is_empty() && resolves.is_empty() {
        bail!("the comment is empty; nothing was sent");
    }
    let kind = args.kind();
    let step = args
        .step
        .map(|number| step_numbered(workspace, id, number))
        .transpose()?;
    let event = workspace.author_without_refresh(EventBody::Commented(Commented {
        item: id.into(),
        text: text.to_string(),
        kind,
        resolves: resolves.clone(),
        step,
        lines: None,
        head: None,
    }))?;
    if let (Some(step), true) = (step, args.done) {
        workspace.author_without_refresh(EventBody::TaskEdited(wf_core::event::TaskEdited {
            task: id,
            changes: vec![Change::StepDone { step, done: true }],
        }))?;
    }
    workspace.refresh()?;
    let comment = CommentId::from(event.id());
    let mut message = format!(
        "wrote {} {} on #{}",
        kind.label(),
        comment.short(),
        id.short()
    );
    if !resolves.is_empty() {
        let ids: Vec<String> = resolves.iter().map(HashId::short).collect();
        message.push_str(&format!(", resolving {}", ids.join(", ")));
    }
    match (args.step, args.done) {
        (Some(number), true) => message.push_str(&format!(", and checked step {number}")),
        (Some(number), false) => message.push_str(&format!(", on step {number}")),
        (None, _) => {}
    }
    // A supervise session is over once it has answered or escalated.
    let supervising = workspace.session().filter(|session| {
        workspace
            .state()
            .session(*session)
            .is_some_and(|session| session.task() == id && session.role() == SessionRole::Supervise)
    });
    if let (Some(_), false) = (supervising, resolves.is_empty()) {
        workspace.end_session(Finish::Supervised)?;
    }
    // A diagnose session is over once it has said what went wrong.
    let diagnosing = workspace.session().filter(|session| {
        workspace
            .state()
            .session(*session)
            .is_some_and(|session| session.task() == id && session.role() == SessionRole::Diagnose)
    });
    if diagnosing.is_some() {
        workspace.end_session(Finish::Diagnosed)?;
    }
    done(json, message, &event, Some(id.into()))
}

/// A comment on a bundle: plain, as blockers, change requests and steps are about work, which
/// happens on tasks.
fn comment_on_bundle(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    bundle: BundleId,
    args: CommentArgs,
) -> anyhow::Result<()> {
    let about_work = args.kind() != CommentKind::Plain
        || !args.resolve.is_empty()
        || args.resolve_blockers
        || args.resolve_change_requests
        || args.step.is_some();
    if about_work {
        bail!(
            "#{} is a bundle: a comment on it is plain, without blockers, change requests, resolves or steps; those go on its tasks",
            bundle.short()
        );
    }
    let mut text = args.text.join(" ");
    if args.edit || (text.is_empty() && mode == Mode::Interactive) {
        text = edit_in_editor(&text, ".md")?;
    }
    let text = text.trim();
    if text.is_empty() {
        bail!("the comment is empty; nothing was sent");
    }
    let event = workspace.author(EventBody::Commented(Commented::plain(bundle.into(), text)))?;
    let message = format!(
        "wrote comment {} on #{}",
        CommentId::from(event.id()).short(),
        bundle.short()
    );
    done(json, message, &event, Some(bundle.into()))
}

/// The id of a step of the item's body, numbered as `wf task show` prints them.
fn step_numbered(
    workspace: &Workspace,
    item: TaskId,
    number: std::num::NonZeroUsize,
) -> anyhow::Result<wf_core::body::StepId> {
    let state = workspace.state();
    let Some(TaskEntry::Live(live)) = state.task(item) else {
        bail!("#{} is archived", item.short());
    };
    let steps: Vec<_> = live.steps().collect();
    match steps.get(number.get() - 1) {
        Some(step) => Ok(step.id),
        None if steps.is_empty() => bail!("#{} has no steps", item.short()),
        None => bail!(
            "#{} has {} steps, there is no step {number}",
            item.short(),
            steps.len()
        ),
    }
}

/// Writes why a move or verdict is made as a plain comment on the item, for the move or verdict
/// to name.
pub(super) fn comment_why(
    workspace: &mut Workspace,
    item: impl Into<ItemId>,
    why: Option<String>,
) -> anyhow::Result<Option<CommentId>> {
    let Some(why) = why.filter(|why| !why.trim().is_empty()) else {
        return Ok(None);
    };
    let written = workspace.author(EventBody::Commented(Commented::plain(
        item.into(),
        why.trim(),
    )))?;
    Ok(Some(CommentId::from(written.id())))
}

/// The blockers and change requests a comment resolves: those named, and every open one of the
/// kinds asked for, as they are open right now. The event names them, so one written meanwhile
/// on another device stays open.
fn comments_to_resolve(
    workspace: &Workspace,
    item: TaskId,
    args: &CommentArgs,
) -> anyhow::Result<Vec<CommentId>> {
    let state = workspace.state();
    let Some(TaskEntry::Live(live)) = state.task(item) else {
        if args.resolve.is_empty() && !args.resolve_blockers && !args.resolve_change_requests {
            return Ok(Vec::new());
        }
        return Err(archived("task", &item));
    };
    let mut resolves = Vec::new();
    for prefix in &args.resolve {
        let comments = live.item().comments().keys().copied();
        resolves.push(wf_core::id::resolve_prefix(prefix, comments)?);
    }
    for (wanted, flag) in [
        (CommentKind::Blocker, args.resolve_blockers),
        (CommentKind::ChangeRequest, args.resolve_change_requests),
    ] {
        if !flag {
            continue;
        }
        let open = open_of_kind(live, wanted);
        if open.is_empty() {
            bail!("#{} has no open {}s", item.short(), wanted.label());
        }
        resolves.extend(open);
    }
    resolves.sort();
    resolves.dedup();
    Ok(resolves)
}

/// The open comments of the kind asked for. A check failure is a change request.
fn open_of_kind(item: &Task, wanted: CommentKind) -> Vec<CommentId> {
    item.item()
        .open_comments()
        .into_iter()
        .filter(|(_, comment)| {
            comment.kind == wanted
                || (wanted.is_change_request() && comment.kind.is_change_request())
        })
        .map(|(id, _)| id)
        .collect()
}

pub(super) fn mentions(json: bool, workspace: &Workspace, target: &str) -> anyhow::Result<()> {
    let state = workspace.state();
    let mention = match refs::parse(target).into_iter().next() {
        Some(Token::Mention(mention)) => mention,
        Some(Token::ItemRef(_) | Token::CommentRef { .. }) | None => {
            return Err(advised(
                format!("`{target}` is not a mention"),
                Remedy::new("write it like @ada or @ada/coder"),
            ));
        }
    };
    let resolved: Option<_> = state.resolver().mention(&mention);
    let resolved = resolved.ok_or_else(|| {
        anyhow!(
            "{} does not name anyone in this workforce",
            Mention::to_string(&mention)
        )
    })?;
    let sources = state.mentions_of(&resolved);
    let mentions = MentionsView {
        target: view::mention_label(state, &resolved),
        sources: sources
            .iter()
            .map(|source| view::source_view(state, source))
            .collect(),
    };
    emit(json, &mentions, render::mentions)
}

/// Marks the mentions on `item` read up to the comment `up_to`, or the newest that waits.
pub(super) fn mentions_read(
    json: bool,
    workspace: &mut Workspace,
    item: &str,
    up_to: Option<String>,
) -> anyhow::Result<()> {
    let id = workspace.resolve_item(item)?;
    let state = workspace.state();
    let Some(live) = state.item(id).filter(|item| item.archived_at().is_none()) else {
        bail!("#{} is archived", id.short());
    };
    let up_to = match up_to {
        Some(prefix) => wf_core::id::resolve_prefix(&prefix, live.comments().keys().copied())?,
        None => state
            .waiting_mentions(live, workspace.principal())
            .last()
            .copied()
            .ok_or_else(|| anyhow!("no mention waits on #{}", id.short()))?,
    };
    let event = workspace.author(EventBody::MentionsRead(MentionsRead { item: id, up_to }))?;
    let message = format!(
        "marked the mentions on #{} read up to {}",
        id.short(),
        up_to.short()
    );
    done(json, message, &event, Some(id))
}

impl CommentArgs {
    /// `--block` and `--request-change` exclude each other.
    fn kind(&self) -> CommentKind {
        match (self.block, self.request_change) {
            (true, _) => CommentKind::Blocker,
            (false, true) => CommentKind::ChangeRequest,
            (false, false) => CommentKind::Plain,
        }
    }
}

#[cfg(test)]
mod tests {
    use wf_core::testing::*;

    use super::*;

    #[test]
    fn resolving_change_requests_takes_check_failures_too_and_no_blockers() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let task: TaskId = fixture
            .apply(&mut state, 0, 2_000, create("work"))
            .id()
            .into();
        let change = fixture.apply(&mut state, 0, 2_001, change_request(task, "rename"));
        let failure = fixture.apply(&mut state, 0, 2_002, check_failure(task, "cargo test"));
        fixture.apply(&mut state, 0, 2_003, blocker(task, "which one?"));
        let Some(TaskEntry::Live(item)) = state.task(task) else {
            unreachable!("the item is live")
        };
        let mut expected = vec![CommentId::from(change.id()), CommentId::from(failure.id())];
        expected.sort();
        let mut open = open_of_kind(item, CommentKind::ChangeRequest);
        open.sort();
        assert_eq!(open, expected);
        assert_eq!(open_of_kind(item, CommentKind::Blocker).len(), 1);
    }
}
