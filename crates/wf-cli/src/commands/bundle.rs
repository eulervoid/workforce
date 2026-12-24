//! `wf bundle`: creating, showing, editing and moving bundles.

use anyhow::Context;
use wf_core::event::{BundleCreated, BundleEdited, BundleMoved, EventBody, ItemRef};
use wf_core::id::{BundleId, HashId};
use wf_core::item::{Bundle, BundleState, Priority};
use wf_core::remedy::Remedy;

use super::comment::comment_why;
use super::{Done, done, edit_until_valid, emit, emit_paged, say_brought};
use crate::cli::*;
use crate::draft::{BundleDraft, NewBundleDraft};
use crate::interactive::{self, Choice, Mode};
use crate::render;
use crate::report::{advised, archived};
use crate::view;
use crate::workspace::Workspace;

pub(super) fn bundle(
    json: bool,
    mode: Mode,
    command: BundleCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    match command {
        BundleCommand::Add(args) => add(json, mode, workspace, args),
        BundleCommand::List { archived } => {
            let bundles = view::bundle_list(workspace.state(), archived);
            emit(json, &bundles, |bundles| render::bundle_list(bundles))
        }
        BundleCommand::Show { bundle } => {
            let id = choose_bundle(workspace, mode, bundle, Archived::Included)?;
            let events = workspace.item_events(&[id.into()])?;
            let state = workspace.state();
            let mut detail = view::bundle_detail(
                state,
                workspace.device_key(),
                &state.dependency_graph(),
                state.bundle(id).expect("resolved ids exist"),
                &events,
            );
            detail.set_cannot_merge(&workspace.machine_faults()?);
            emit_paged(json, mode, &detail, render::bundle_detail)
        }
        BundleCommand::Edit(args) => edit(json, mode, workspace, args),
        BundleCommand::Open(args) => move_bundle(json, mode, workspace, args, BundleState::Open),
        BundleCommand::Draft(args) => move_bundle(json, mode, workspace, args, BundleState::Draft),
        BundleCommand::Done(args) => move_bundle(json, mode, workspace, args, BundleState::Done),
        BundleCommand::Cancel(args) => {
            move_bundle(json, mode, workspace, args, BundleState::Cancelled)
        }
        BundleCommand::Archive { bundle } => {
            let id = choose_bundle(workspace, mode, bundle, Archived::Excluded)?;
            let event = workspace.author(EventBody::ItemArchived(ItemRef { item: id.into() }))?;
            done(
                json,
                format!("archived bundle #{}", id.short()),
                &event,
                Some(id.into()),
            )
        }
        BundleCommand::Unarchive { bundle } => {
            let id = choose_bundle(workspace, mode, bundle, Archived::Only)?;
            let event = workspace.author(EventBody::ItemUnarchived(ItemRef { item: id.into() }))?;
            done(
                json,
                format!("unarchived bundle #{}", id.short()),
                &event,
                Some(id.into()),
            )
        }
    }
}

/// Which bundles a picker offers.
#[derive(Clone, Copy)]
enum Archived {
    Excluded,
    Included,
    Only,
}

fn choose_bundle(
    workspace: &Workspace,
    mode: Mode,
    given: Option<String>,
    archived: Archived,
) -> anyhow::Result<BundleId> {
    if let Some(bundle) = given {
        return workspace.resolve_bundle(&bundle);
    }
    if mode == Mode::Scripted {
        return Err(advised(
            "missing bundle",
            Remedy::new("pass a bundle id, or run at a terminal to pick one"),
        ));
    }
    let choices: Vec<Choice> = view::bundle_list(workspace.state(), true)
        .iter()
        .filter(|bundle| match archived {
            Archived::Excluded => !bundle.archived,
            Archived::Included => true,
            Archived::Only => bundle.archived,
        })
        .map(|bundle| Choice {
            value: bundle.id.to_base32(),
            label: render::bundle_choice(bundle),
        })
        .collect();
    if choices.is_empty() {
        return Err(advised(
            "there is no bundle to pick",
            Remedy::run("create one", "wf bundle add"),
        ));
    }
    let picked = interactive::pick("bundle", choices)?;
    workspace.resolve_bundle(&picked)
}

fn add(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: BundleAddArgs,
) -> anyhow::Result<()> {
    let wants_editor = args.edit || (args.title.is_none() && mode == Mode::Interactive);
    if args.title.is_none() && !wants_editor {
        return Err(advised(
            "missing --title",
            Remedy::new("pass it, or run at a terminal to write the bundle in your editor"),
        ));
    }
    let mut new_bundle = NewBundleDraft {
        state: match args.draft {
            true => BundleState::Draft,
            false => BundleState::Open,
        },
        draft: BundleDraft {
            title: args.title.unwrap_or_default(),
            body: args.body.unwrap_or_default(),
            priority: Some(args.priority.unwrap_or(Priority::DEFAULT)),
            target: args.target,
        },
    };
    if wants_editor {
        new_bundle = edit_until_valid(
            &new_bundle.to_markdown()?,
            ".md",
            NewBundleDraft::from_markdown,
        )?;
    }
    let body = EventBody::BundleCreated(BundleCreated {
        title: new_bundle.draft.title,
        body: new_bundle.draft.body,
        priority: new_bundle.draft.priority,
        target: new_bundle.draft.target,
        state: new_bundle.state,
    });
    say_brought(json, workspace.bring_target_of(&body)?);
    let event = workspace.author(body)?;
    let id = BundleId::from(event.id());
    let state = workspace.state();
    let created = view::bundle_summary(state, state.bundle(id).expect("just created"));
    emit(json, &created, |created| {
        format!(
            "created bundle #{}\n{}",
            created.id.short(),
            render::bundle_list(std::slice::from_ref(created))
        )
    })
}

fn edit(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: BundleEditArgs,
) -> anyhow::Result<()> {
    let id = choose_bundle(workspace, mode, args.bundle.clone(), Archived::Excluded)?;
    let has_flags = args.title.is_some()
        || args.body.is_some()
        || args.priority.is_some()
        || args.target.is_some()
        || args.no_target;
    let changes = {
        let bundle: &Bundle = workspace.state().bundle(id).expect("resolved ids exist");
        if bundle.item().archived_at().is_some() {
            return Err(archived("bundle", &id));
        }
        let wants_editor = args.edit || (!has_flags && mode == Mode::Interactive);
        if !has_flags && !wants_editor {
            return Err(advised(
                "nothing to change",
                Remedy::new("pass flags, or run at a terminal to edit in your editor"),
            ));
        }
        let current = BundleDraft::of(bundle);
        let mut draft = current.clone();
        if let Some(title) = args.title {
            draft.title = title;
        }
        if let Some(body) = args.body {
            draft.body = body;
        }
        if let Some(priority) = args.priority {
            draft.priority = Some(priority);
        }
        if args.target.is_some() {
            draft.target = args.target;
        }
        if args.no_target {
            draft.target = None;
        }
        if wants_editor {
            draft = edit_until_valid(&draft.to_markdown()?, ".md", BundleDraft::from_markdown)?;
        }
        draft.changes(&current, bundle)
    };
    if changes.is_empty() {
        return emit(
            json,
            &Done {
                message: "nothing changed".into(),
                event: None,
                session: None,
                item: Some(id.to_base32()),
            },
            |done| format!("{}\n", done.message),
        );
    }
    let body = EventBody::BundleEdited(BundleEdited {
        bundle: id,
        changes,
    });
    say_brought(json, workspace.bring_target_of(&body)?);
    let event = workspace.author(body)?;
    done(
        json,
        format!("edited bundle #{}", id.short()),
        &event,
        Some(id.into()),
    )
}

/// What the verb for moving a bundle to `state` says it did.
fn moved_verb(state: BundleState) -> &'static str {
    match state {
        BundleState::Draft => "held back",
        BundleState::Open => "opened",
        BundleState::Done => "done",
        BundleState::Cancelled => "cancelled",
    }
}

/// Moves the bundle with one `BundleMoved`; its tasks stay where they are.
fn move_bundle(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: BundleMoveArgs,
    to: BundleState,
) -> anyhow::Result<()> {
    let id = choose_bundle(workspace, mode, args.bundle, Archived::Excluded)?;
    {
        let state = workspace.state();
        let bundle = state.bundle(id).expect("resolved ids exist");
        if bundle.item().archived_at().is_some() {
            return Err(archived("bundle", &id));
        }
        if bundle.state() == to {
            return emit(
                json,
                &Done {
                    message: format!("#{} is already {to}", id.short()),
                    event: None,
                    session: None,
                    item: Some(id.to_base32()),
                },
                |done| format!("{}\n", done.message),
            );
        }
        let probe = EventBody::BundleMoved(BundleMoved {
            bundle: id,
            to,
            because: None,
        });
        state
            .check_actor(workspace.device_key(), workspace.actor(), &probe)
            .and_then(|()| state.check_policy(&probe))
            .with_context(|| format!("#{} cannot be moved", id.short()))?;
    }
    let because = comment_why(workspace, id, args.note)?;
    let event = workspace.author(EventBody::BundleMoved(BundleMoved {
        bundle: id,
        to,
        because,
    }))?;
    done(
        json,
        format!("{} bundle #{}", moved_verb(to), id.short()),
        &event,
        Some(id.into()),
    )
}
