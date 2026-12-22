//! `wf task`: creating, showing, editing, moving and linking items.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use anyhow::{Context, bail};
use jiff::Timestamp;
use serde::Serialize;
use wf_core::crdt::SetChange;
use wf_core::event::{Change, EventBody, ItemRef, TaskCreated, TaskLinked, TaskMoved};
use wf_core::id::{BundleId, HashId, TaskId};
use wf_core::item::{Merge, Priority, Task, TaskEntry, TaskState};
use wf_core::search::{Query, SearchScope, SearchedText, search as search_state};
use wf_core::session::SessionRole;
use wf_core::state::State;
use wf_core::validate::OneOf;

use super::comment::comment_why;
use super::vcs::{checkout, diff, diff_at, path};
use super::{Done, done, edit_until_valid, emit, emit_paged};
use crate::cli::*;
use crate::draft::{Draft, NewItemDraft};
use crate::interactive::{self, Choice, Mode};
use crate::render;
use crate::view::{self, ItemSummary, SearchHitView};
use crate::workspace::Workspace;

/// The items, the live ones in `order` and the archived ones after them by when they were
/// archived.
pub(crate) fn sorted_views(state: &State, scope: Scope, order: TaskOrder) -> Vec<TaskEntry<'_>> {
    let mut views: Vec<TaskEntry<'_>> = state
        .tasks()
        .filter(|view| scope.includes(state, view))
        .collect();
    views.sort_by(|first, second| match (first, second) {
        (TaskEntry::Live(first), TaskEntry::Live(second)) => {
            compare_items(state, order, first, second)
        }
        (TaskEntry::Live(_), TaskEntry::Archived(_)) => Ordering::Less,
        (TaskEntry::Archived(_), TaskEntry::Live(_)) => Ordering::Greater,
        (TaskEntry::Archived(first), TaskEntry::Archived(second)) => {
            (first.archived_at(), first.id()).cmp(&(second.archived_at(), second.id()))
        }
    });
    views
}

fn compare_items(state: &State, order: TaskOrder, first: &Task, second: &Task) -> Ordering {
    let by_priority = |first: &Task, second: &Task| first.cmp_by_priority(second);
    match order {
        TaskOrder::Priority => by_priority(first, second),
        TaskOrder::Created => (first.created(), first.id()).cmp(&(second.created(), second.id())),
        TaskOrder::Merged => {
            let merged_at = |item: &Task| item.latest_merge().map(Merge::merged_at);
            match (merged_at(first), merged_at(second)) {
                (Some(first_at), Some(second_at)) => {
                    (first_at, first.id()).cmp(&(second_at, second.id()))
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => by_priority(first, second),
            }
        }
        TaskOrder::State => state
            .shown_state(first.id())
            .cmp(&state.shown_state(second.id()))
            .then_with(|| by_priority(first, second)),
    }
}

/// Which items a picker offers.
#[derive(Clone, Copy)]
pub(crate) enum Scope {
    Live,
    /// Live items that no live work session holds, to start one on.
    Unclaimed,
    Archived,
    Any,
}

impl Scope {
    fn includes(self, state: &State, view: &TaskEntry<'_>) -> bool {
        match (self, view) {
            (Scope::Unclaimed, TaskEntry::Live(item)) => {
                state.holder(item.id(), &SessionRole::Work).is_none()
            }
            (Scope::Any, _)
            | (Scope::Live, TaskEntry::Live(_))
            | (Scope::Archived, TaskEntry::Archived(_)) => true,
            (Scope::Live | Scope::Unclaimed, TaskEntry::Archived(_))
            | (Scope::Archived, TaskEntry::Live(_)) => false,
        }
    }
}

fn item_choice(summary: &ItemSummary) -> Choice {
    Choice {
        value: summary.id.to_base32(),
        label: render::item_choice(summary),
    }
}

fn pick_item(
    workspace: &Workspace,
    mode: Mode,
    scope: Scope,
    what: &str,
) -> anyhow::Result<TaskId> {
    if mode == Mode::Scripted {
        bail!("missing {what}; pass a task id, or run at a terminal to pick one");
    }
    let state = workspace.state();
    let graph = state.dependency_graph();
    let choices = sorted_views(state, scope, TaskOrder::Priority)
        .into_iter()
        .map(|view| item_choice(&view::summary(state, &graph, view)))
        .collect();
    let picked = interactive::pick(what, choices)?;
    workspace.resolve_task(&picked)
}

pub(crate) fn choose_task(
    workspace: &Workspace,
    mode: Mode,
    given: Option<String>,
    scope: Scope,
) -> anyhow::Result<TaskId> {
    match given {
        Some(item) => workspace.resolve_task(&item),
        None => pick_item(workspace, mode, scope, "task"),
    }
}

/// Gives `new_item` the default priority when none is set, as `wf task add` presets it.
pub(crate) fn preset_priority(new_item: &mut NewItemDraft) {
    new_item.draft.priority.get_or_insert(Priority::DEFAULT);
}

/// A task that was created, and whether the state could be read again after.
pub(crate) struct Created {
    pub task: TaskId,
    pub settled: anyhow::Result<()>,
}

/// Creates the item `new_item` describes, in its bundle and with its dependencies from its one
/// event, so nothing starts it in between.
pub(crate) fn create_task(
    workspace: &mut Workspace,
    new_item: NewItemDraft,
) -> anyhow::Result<Created> {
    let draft = new_item.draft;
    let bundle = draft
        .bundle
        .as_deref()
        .map(|bundle| workspace.resolve_bundle(bundle))
        .transpose()?;
    let depends_on: BTreeSet<TaskId> = new_item
        .depends_on
        .iter()
        .map(|target| workspace.resolve_task(target))
        .collect::<anyhow::Result<_>>()?;
    let event = workspace.author_without_refresh(EventBody::TaskCreated(TaskCreated {
        title: draft.title,
        body: draft.body,
        priority: draft.priority,
        lane: draft.lane,
        labels: draft.labels.into_iter().collect(),
        requires: draft.requires.into_iter().collect(),
        review: draft.review,
        recovery: draft.recovery,
        bundle,
        depends_on: depends_on.into_iter().collect(),
        state: new_item.state,
    }))?;
    Ok(Created {
        task: TaskId::from(event.id()),
        settled: workspace.refresh(),
    })
}

/// The edits that turn `item` into `draft`, its bundle resolved.
pub(crate) fn draft_changes(
    workspace: &Workspace,
    item: &Task,
    draft: &Draft,
) -> anyhow::Result<Vec<Change>> {
    let mut changes = draft.changes(item);
    let bundle = draft
        .bundle
        .as_deref()
        .map(|bundle| workspace.resolve_bundle(bundle))
        .transpose()?;
    if bundle != item.bundle() {
        changes.push(Change::Bundle(bundle));
    }
    Ok(changes)
}

pub(super) fn task(
    json: bool,
    mode: Mode,
    command: TaskCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    match command {
        TaskCommand::Add(args) => {
            let wants_editor = args.edit || (args.title.is_none() && mode == Mode::Interactive);
            if args.title.is_none() && !wants_editor {
                bail!("missing --title; run at a terminal to write the task in your editor");
            }
            let mut new_item = NewItemDraft {
                state: match args.draft {
                    true => TaskState::Draft,
                    false => TaskState::Open,
                },
                depends_on: args.depends_on.into_iter().collect(),
                draft: Draft {
                    title: args.title.unwrap_or_default(),
                    body: args.body.unwrap_or_default(),
                    priority: args.priority,
                    lane: args.lane,
                    labels: args.labels.into_iter().collect(),
                    requires: args.requires.into_iter().collect(),
                    review: args.review,
                    recovery: args.recovery,
                    bundle: args.bundle,
                },
            };
            preset_priority(&mut new_item);
            if wants_editor {
                new_item =
                    edit_until_valid(&new_item.to_markdown()?, ".md", NewItemDraft::from_markdown)?;
            }
            let created = create_task(workspace, new_item)?;
            created.settled?;
            let id = created.task;
            let state = workspace.state();
            let graph = state.dependency_graph();
            let created = view::summary(state, &graph, state.task(id).expect("just created"));
            emit(json, &created, |created| {
                format!(
                    "created #{}\n{}",
                    created.id.short(),
                    render::item_list(std::slice::from_ref(created))
                )
            })
        }
        TaskCommand::List(args) => {
            let state = workspace.state();
            check_list_filters(state, &args.filters)?;
            let graph = state.dependency_graph();
            let views = sorted_views(
                state,
                if args.filters.archived {
                    Scope::Any
                } else {
                    Scope::Live
                },
                args.sort,
            );
            let dispatchable = dispatchable_items(workspace, &args.filters)?;
            let bundle = bundle_filter(workspace, &args.filters)?;
            let mut entries: Vec<ItemSummary> = views
                .into_iter()
                .map(|view| view::summary(state, &graph, view))
                .filter(|summary| {
                    passes_filters(summary, &args.filters, dispatchable.as_ref(), bundle)
                })
                .collect();
            let faults = workspace.machine_faults()?;
            for entry in &mut entries {
                entry.set_cannot_merge(&faults);
            }
            match args.group_by {
                None => emit(json, &entries, |items| render::item_list(items)),
                Some(grouping) => {
                    let groups = view::group_items(grouping, entries);
                    emit(json, &groups, |groups| {
                        render::item_groups(grouping, groups)
                    })
                }
            }
        }
        TaskCommand::Search(args) => search(json, workspace, args),
        TaskCommand::Show { task: item } => {
            let id = choose_task(workspace, mode, item, Scope::Any)?;
            show(json, mode, workspace, id)
        }
        TaskCommand::Edit(args) => edit(json, mode, workspace, args),
        TaskCommand::Check(args) => check(json, workspace, args),
        TaskCommand::Open(args) => move_items(json, mode, workspace, args, TaskState::Open),
        TaskCommand::Draft(args) => move_items(json, mode, workspace, args, TaskState::Draft),
        TaskCommand::Review(args) => move_items(json, mode, workspace, args, TaskState::Review),
        TaskCommand::Done(args) => move_items(json, mode, workspace, args, TaskState::Done),
        TaskCommand::Cancel(args) => move_items(json, mode, workspace, args, TaskState::Cancelled),
        TaskCommand::Link(args) => link(json, mode, workspace, args),
        TaskCommand::Diff {
            task: item,
            at,
            git_args,
        } => {
            // `--json` after the item is wf's, not git's, though clap passes it on.
            let (json_flags, mut git_args): (Vec<String>, Vec<String>) =
                git_args.into_iter().partition(|arg| arg == "--json");
            // Clap takes a leading `--` (`wf task diff k3f -- src/`) for itself; git needs it.
            if git_args.first().is_some_and(|arg| !arg.starts_with('-')) {
                git_args.insert(0, "--".to_string());
            }
            let json = json || !json_flags.is_empty();
            let mode = if json { Mode::Scripted } else { mode };
            let id = choose_task(workspace, mode, item, Scope::Live)?;
            match at {
                Some(comment) => diff_at(json, workspace, id, &comment),
                None => diff(json, mode, workspace, id, &git_args),
            }
        }
        TaskCommand::Checkout { task: item } => checkout(json, mode, workspace, item),
        TaskCommand::Path { task: item } => path(json, mode, workspace, item),
        TaskCommand::Archive {
            done: archive_done,
            cancelled,
            ..
        } if archive_done || cancelled => {
            let states: Vec<TaskState> = [
                (archive_done, TaskState::Done),
                (cancelled, TaskState::Cancelled),
            ]
            .into_iter()
            .filter_map(|(wanted, state)| wanted.then_some(state))
            .collect();
            archive_finished(json, workspace, &states)
        }
        TaskCommand::Archive { task: item, .. } => {
            let id = choose_task(workspace, mode, item, Scope::Live)?;
            let event = workspace.author(EventBody::ItemArchived(ItemRef { item: id.into() }))?;
            done(
                json,
                format!("archived #{}", id.short()),
                &event,
                Some(id.into()),
            )
        }
        TaskCommand::Unarchive { task: item } => {
            let id = choose_task(workspace, mode, item, Scope::Archived)?;
            let event = workspace.author(EventBody::ItemUnarchived(ItemRef { item: id.into() }))?;
            done(
                json,
                format!("unarchived #{}", id.short()),
                &event,
                Some(id.into()),
            )
        }
    }
}

#[derive(Serialize)]
struct Moved {
    message: String,
    /// One `TaskMoved` event per item moved, in the order of `items`.
    events: Vec<String>,
    items: Vec<String>,
    /// Items that were in the state already, so nothing was written for them.
    unchanged: Vec<String>,
}

/// What the verb for moving an item to `state` says it did.
fn moved_verb(state: TaskState) -> &'static str {
    match state {
        TaskState::Draft => "held back",
        TaskState::Open => "opened",
        TaskState::Active => "made active",
        TaskState::Review => "put in review",
        TaskState::Done => "done",
        TaskState::Cancelled => "cancelled",
    }
}

/// Moves each of `args.items`, or one picked at a terminal, to `to`. Every item is checked before
/// anything is written, so a typo moves none of them.
fn move_items(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: TaskMoveArgs,
    to: TaskState,
) -> anyhow::Result<()> {
    let ids: Vec<TaskId> = if args.tasks.is_empty() {
        vec![choose_task(workspace, mode, None, Scope::Live)?]
    } else {
        let mut ids = Vec::new();
        for item in &args.tasks {
            let id = workspace.resolve_task(item)?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    };
    let mut moving = Vec::new();
    let mut unchanged = Vec::new();
    {
        let state = workspace.state();
        for id in &ids {
            let TaskEntry::Live(live) = state.task(*id).expect("resolved ids exist") else {
                bail!("#{} is archived; unarchive it first", id.short());
            };
            if live.state() == to {
                unchanged.push(*id);
                continue;
            }
            let probe = EventBody::TaskMoved(TaskMoved {
                task: *id,
                to,
                by_session: None,
                because: None,
            });
            state
                .check_actor(workspace.device_key(), workspace.actor(), &probe)
                .and_then(|()| state.check_policy(&probe))
                .with_context(|| format!("#{} cannot be moved, so nothing was", id.short()))?;
            moving.push(*id);
        }
    }
    let mut events = Vec::with_capacity(moving.len());
    for id in &moving {
        let because = comment_why(workspace, *id, args.note.clone())?;
        let event = workspace.author(EventBody::TaskMoved(TaskMoved {
            task: *id,
            to,
            by_session: None,
            because,
        }))?;
        events.push(event.id().to_string());
    }
    let list = |ids: &[TaskId]| {
        ids.iter()
            .map(|id| format!("#{}", id.short()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut message = match moving.as_slice() {
        [] => String::new(),
        moved => format!("{} {}", moved_verb(to), list(moved)),
    };
    if !unchanged.is_empty() {
        if !message.is_empty() {
            message.push_str("; ");
        }
        message.push_str(&format!("{} already {to}", list(&unchanged)));
    }
    emit(
        json,
        &Moved {
            message,
            events,
            items: moving.iter().map(|id| id.to_base32()).collect(),
            unchanged: unchanged.iter().map(|id| id.to_base32()).collect(),
        },
        |moved| format!("{}\n", moved.message),
    )
}

#[derive(Serialize)]
struct ArchivedFinished {
    message: String,
    /// One `ItemArchived` event per item, in the order of `items`.
    events: Vec<String>,
    items: Vec<String>,
}

/// Archives every live item whose state is one of `states`.
fn archive_finished(
    json: bool,
    workspace: &mut Workspace,
    states: &[TaskState],
) -> anyhow::Result<()> {
    let ids: Vec<TaskId> = {
        let state = workspace.state();
        sorted_views(state, Scope::Live, TaskOrder::Priority)
            .into_iter()
            .filter(|view| states.contains(&view.state()))
            .map(|view| view.id())
            .collect()
    };
    let mut events = Vec::with_capacity(ids.len());
    for id in &ids {
        let event = workspace.author(EventBody::ItemArchived(ItemRef { item: (*id).into() }))?;
        events.push(event.id().to_string());
    }
    let which = states
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" or ");
    let message = match ids.len() {
        0 => format!("nothing to archive: no live task is {which}"),
        count => format!(
            "archived {count} {}: {}",
            if count == 1 { "task" } else { "tasks" },
            ids.iter()
                .map(|id| format!("#{}", id.short()))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    };
    emit(
        json,
        &ArchivedFinished {
            message,
            events,
            items: ids.iter().map(|id| id.to_base32()).collect(),
        },
        |archived| format!("{}\n", archived.message),
    )
}

#[derive(Serialize)]
struct ArchivedShown {
    #[serde(flatten)]
    summary: ItemSummary,
    archived_at: Timestamp,
    note: &'static str,
}

fn show(json: bool, mode: Mode, workspace: &Workspace, id: TaskId) -> anyhow::Result<()> {
    let state = workspace.state();
    match state.task(id).expect("resolved ids exist") {
        TaskEntry::Archived(stub) => {
            let graph = state.dependency_graph();
            let shown = ArchivedShown {
                summary: view::summary(state, &graph, TaskEntry::Archived(stub)),
                archived_at: view::timestamp(stub.archived_at()),
                note: "archived: body and discussion load from the log on demand; `wf task unarchive` restores the item",
            };
            emit_paged(json, mode, &shown, |archived| {
                format!(
                    "{}archived {}\n{}\n",
                    render::item_list(std::slice::from_ref(&archived.summary)),
                    archived.archived_at,
                    archived.note
                )
            })
        }
        TaskEntry::Live(item) => {
            let events = workspace.item_events(&[id.into()])?;
            let mut detail = view::item_detail(
                state,
                workspace.device_key(),
                &state.dependency_graph(),
                &state.inbox(workspace.principal()),
                item,
                &events,
                wf_store::now_ms(),
            );
            detail.set_merging(view::merging(
                state,
                &workspace.merges()?,
                id,
                wf_store::now_ms(),
            ));
            detail.set_cannot_merge(state, &workspace.machine_faults()?);
            emit_paged(json, mode, &detail, render::item_detail)
        }
    }
}

fn edit(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: TaskEditArgs,
) -> anyhow::Result<()> {
    let id = choose_task(workspace, mode, args.task.clone(), Scope::Live)?;
    let changes = {
        let state = workspace.state();
        let TaskEntry::Live(item) = state.task(id).expect("resolved ids exist") else {
            bail!("#{} is archived; unarchive it to edit", id.short());
        };
        let current = Draft::of(item);
        let wants_editor = args.edit || (!args.has_changes() && mode == Mode::Interactive);
        if !args.has_changes() && !wants_editor {
            bail!("nothing to change; pass flags, or run at a terminal to edit in your editor");
        }
        let mut draft = current;
        if let Some(title) = args.title {
            draft.title = title;
        }
        if let Some(body) = args.body {
            draft.body = body;
        }
        if let Some(priority) = args.priority {
            draft.priority = Some(priority);
        }
        if let Some(lane) = args.lane {
            draft.lane = Some(lane);
        }
        if let Some(review) = args.review {
            draft.review = review.into_level();
        }
        if let Some(recovery) = args.recovery {
            draft.recovery = recovery.into_level();
        }
        draft.labels.extend(args.add_labels);
        for label in &args.remove_labels {
            draft.labels.remove(label);
        }
        draft.requires.extend(args.add_requires);
        for requirement in &args.remove_requires {
            draft.requires.remove(requirement);
        }
        if args.bundle.is_some() {
            draft.bundle = args.bundle;
        }
        if args.no_bundle {
            draft.bundle = None;
        }
        if wants_editor {
            draft = edit_until_valid(&draft.to_markdown()?, ".md", Draft::from_markdown)?;
        }
        draft_changes(workspace, item, &draft)?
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
    let event = workspace.author(EventBody::TaskEdited(wf_core::event::TaskEdited {
        task: id,
        changes,
    }))?;
    done(
        json,
        format!("edited #{}", id.short()),
        &event,
        Some(id.into()),
    )
}

fn check(json: bool, workspace: &mut Workspace, args: TaskCheckArgs) -> anyhow::Result<()> {
    let id = workspace.resolve_task(&args.task)?;
    let ticked = !args.remove;
    let (changes, message) = {
        let TaskEntry::Live(item) = workspace.state().task(id).expect("resolved ids exist") else {
            bail!("#{} is archived; unarchive it to edit", id.short());
        };
        let steps: Vec<_> = item.steps().collect();
        let mut chosen = Vec::new();
        for number in args
            .numbers
            .iter()
            .map(|number| number.get())
            .collect::<BTreeSet<_>>()
        {
            match steps.get(number - 1) {
                Some(step) => chosen.push(*step),
                None if steps.is_empty() => bail!("#{} has no steps", id.short()),
                None => bail!(
                    "#{} has {} steps, there is no step {number}",
                    id.short(),
                    steps.len()
                ),
            }
        }
        let verb = if ticked { "checked" } else { "unchecked" };
        let (changing, unchanged): (Vec<_>, Vec<_>) =
            chosen.into_iter().partition(|step| step.done != ticked);
        let label = |step: &wf_core::body::Step<'_>| {
            let first_line = step.text.lines().next().unwrap_or_default();
            format!("[{}] {first_line}", step.number)
        };
        if changing.is_empty() {
            let labels: Vec<String> = unchanged.iter().map(label).collect();
            return emit(
                json,
                &Done {
                    message: format!("nothing changed: {} already {verb}", labels.join(", ")),
                    event: None,
                    session: None,
                    item: Some(id.to_base32()),
                },
                |done| format!("{}\n", done.message),
            );
        }
        let done_count = steps.iter().filter(|step| step.done).count();
        let done_count = if ticked {
            done_count + changing.len()
        } else {
            done_count - changing.len()
        };
        let labels: Vec<String> = changing.iter().map(label).collect();
        let changes: Vec<Change> = changing
            .iter()
            .map(|step| Change::StepDone {
                step: step.id,
                done: ticked,
            })
            .collect();
        (
            changes,
            format!(
                "{verb} {} ({done_count}/{} done)",
                labels.join(", "),
                steps.len()
            ),
        )
    };
    let event = workspace.author(EventBody::TaskEdited(wf_core::event::TaskEdited {
        task: id,
        changes,
    }))?;
    done(json, message, &event, Some(id.into()))
}

/// Refuses a `--lane` that no item can have, instead of listing nothing.
fn check_list_filters(state: &State, args: &TaskFilterArgs) -> anyhow::Result<()> {
    let policy = &state.policy().expect("a workforce has a policy").policy;
    if let Some(lane) = &args.lane
        && !policy.lanes.contains_key(lane)
    {
        bail!(
            "there is no lane `{lane}`; {}",
            OneOf::new(policy.lanes.keys())
        );
    }
    Ok(())
}

/// The items the `--for` agent would be given, when the filters name one.
fn dispatchable_items(
    workspace: &Workspace,
    filters: &TaskFilterArgs,
) -> anyhow::Result<Option<BTreeSet<TaskId>>> {
    let Some(name) = &filters.for_agent else {
        return Ok(None);
    };
    let state = workspace.state();
    let device = workspace.device_key();
    let principal = workspace.principal();
    if state.agent(name, principal).is_none() {
        bail!("{name} is not an agent of yours; see `wf agent list`");
    }
    let agent = wf_core::identity::AgentId {
        principal,
        name: name.clone(),
    };
    Ok(Some(
        state
            .dispatchable(device, &agent, &Default::default())
            .iter()
            .map(|item| item.id())
            .collect(),
    ))
}

fn passes_filters(
    summary: &ItemSummary,
    filters: &TaskFilterArgs,
    dispatchable: Option<&BTreeSet<TaskId>>,
    bundle: Option<BundleId>,
) -> bool {
    (filters.state.is_empty() || filters.state.contains(&summary.state))
        && filters.accepts(summary.readiness)
        && filters
            .label
            .as_ref()
            .is_none_or(|wanted| summary.labels.contains(&wanted.to_string()))
        && filters
            .lane
            .as_ref()
            .is_none_or(|wanted| summary.lane.as_deref() == Some(wanted.as_str()))
        && filters
            .priority
            .is_none_or(|wanted| summary.priority == Some(wanted))
        && dispatchable.is_none_or(|offered| offered.contains(&summary.id))
        && bundle.is_none_or(|wanted| {
            summary
                .bundle
                .as_ref()
                .is_some_and(|bundle| bundle.id == wanted)
        })
}

/// The bundle `--bundle` names, if it names one.
fn bundle_filter(
    workspace: &Workspace,
    filters: &TaskFilterArgs,
) -> anyhow::Result<Option<BundleId>> {
    filters
        .bundle
        .as_deref()
        .map(|bundle| workspace.resolve_bundle(bundle))
        .transpose()
}

fn search(json: bool, workspace: &Workspace, args: TaskSearchArgs) -> anyhow::Result<()> {
    let state = workspace.state();
    check_list_filters(state, &args.filters)?;
    let query = Query::parse(&args.query.join(" "), SearchedText::FullText)
        .context("give at least one word to search for")?;
    let dispatchable = dispatchable_items(workspace, &args.filters)?;
    let bundle = bundle_filter(workspace, &args.filters)?;
    let comment_texts = view::comment_texts(&workspace.events()?);
    let graph = state.dependency_graph();
    let mut hits: Vec<SearchHitView> = search_state(
        state,
        &query,
        &comment_texts,
        if args.filters.archived {
            SearchScope::LiveAndArchived
        } else {
            SearchScope::Live
        },
    )
    .iter()
    .map(|hit| view::search_hit_view(state, &graph, hit))
    .filter(|hit| passes_filters(&hit.item, &args.filters, dispatchable.as_ref(), bundle))
    .collect();
    let faults = workspace.machine_faults()?;
    for hit in &mut hits {
        hit.item.set_cannot_merge(&faults);
    }
    emit(json, &hits, |hits| render::search_hits(hits))
}

fn link(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: TaskLinkArgs,
) -> anyhow::Result<()> {
    let id = choose_task(workspace, mode, args.task, Scope::Live)?;
    let link = if let Some(target) = args.depends_on {
        depends_on(workspace, id, workspace.resolve_task(&target)?)?
    } else if let Some(target) = args.remove_depends_on {
        remove_depends_on(workspace, id, workspace.resolve_task(&target)?)?
    } else if mode == Mode::Scripted {
        bail!("missing link; pass --depends-on or --remove-depends-on");
    } else {
        match pick_link_action()? {
            LinkAction::DependsOn => {
                let target = pick_item(workspace, mode, Scope::Live, "task to depend on")?;
                depends_on(workspace, id, target)?
            }
            LinkAction::RemoveDependsOn => {
                let target = pick_dependency(workspace, id)?;
                remove_depends_on(workspace, id, target)?
            }
        }
    };
    match link {
        Link::Change { change, message } => {
            let event = workspace.author(EventBody::TaskLinked(TaskLinked {
                task: id,
                depends_on: change,
            }))?;
            done(json, message, &event, Some(id.into()))
        }
        Link::Unchanged { why } => emit(
            json,
            &Done {
                message: format!("nothing changed: {why}"),
                event: None,
                session: None,
                item: Some(id.to_base32()),
            },
            |done| format!("{}\n", done.message),
        ),
    }
}

/// What a link that was asked for comes to.
enum Link {
    Change {
        change: SetChange<TaskId>,
        message: String,
    },
    /// The tasks are linked, or not linked, as asked for already.
    Unchanged { why: String },
}

/// What `wf task link` can do, when the picker asks.
#[derive(Clone, Copy)]
enum LinkAction {
    DependsOn,
    RemoveDependsOn,
}

impl LinkAction {
    const ALL: [LinkAction; 2] = [LinkAction::DependsOn, LinkAction::RemoveDependsOn];

    fn label(self) -> &'static str {
        match self {
            LinkAction::DependsOn => "depends on",
            LinkAction::RemoveDependsOn => "no longer depends on",
        }
    }
}

fn pick_link_action() -> anyhow::Result<LinkAction> {
    let picked = interactive::pick(
        "link",
        LinkAction::ALL
            .into_iter()
            .map(|action| Choice {
                value: action.label().to_string(),
                label: action.label().to_string(),
            })
            .collect(),
    )?;
    Ok(LinkAction::ALL
        .into_iter()
        .find(|action| action.label() == picked)
        .expect("the picker returns one of its choices"))
}

fn depends_on(workspace: &Workspace, id: TaskId, target: TaskId) -> anyhow::Result<Link> {
    let (id_short, target_short) = (id.short(), target.short());
    if live_task(workspace, id)?.depends_on().contains(&target) {
        return Ok(Link::Unchanged {
            why: format!("#{id_short} depends on #{target_short} already"),
        });
    }
    Ok(Link::Change {
        change: SetChange::Add(target),
        message: format!("#{id_short} now depends on #{target_short}"),
    })
}

fn remove_depends_on(workspace: &Workspace, id: TaskId, target: TaskId) -> anyhow::Result<Link> {
    let (id_short, target_short) = (id.short(), target.short());
    let depends_on = live_task(workspace, id)?.depends_on();
    if !depends_on.contains(&target) {
        return Ok(Link::Unchanged {
            why: format!("#{id_short} does not depend on #{target_short}"),
        });
    }
    Ok(Link::Change {
        change: depends_on.removal(&target),
        message: format!("#{id_short} no longer depends on #{target_short}"),
    })
}

fn live_task(workspace: &Workspace, id: TaskId) -> anyhow::Result<&Task> {
    match workspace.state().task(id).expect("resolved ids exist") {
        TaskEntry::Live(task) => Ok(task),
        TaskEntry::Archived(_) => bail!("#{} is archived; unarchive it first", id.short()),
    }
}

fn pick_dependency(workspace: &Workspace, id: TaskId) -> anyhow::Result<TaskId> {
    let state = workspace.state();
    let graph = state.dependency_graph();
    let choices = live_task(workspace, id)?
        .depends_on()
        .values()
        .filter_map(|dependency| state.task(*dependency))
        .map(|view| item_choice(&view::summary(state, &graph, view)))
        .collect();
    workspace.resolve_task(&interactive::pick("dependency", choices)?)
}

#[cfg(test)]
mod tests {
    use wf_core::session::CommitId;
    use wf_core::testing::{
        Fixture, create, define_agent, edit, merged, moved, start_session, submit_session,
    };

    use super::*;

    #[test]
    fn the_start_picker_leaves_out_an_item_with_a_live_session() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        let busy = TaskId::from(fixture.apply(&mut state, 0, 2_001, create("Busy")).id());
        let free = TaskId::from(fixture.apply(&mut state, 0, 2_002, create("Free")).id());
        fixture.apply(&mut state, 0, 3_000, start_session("coder", busy));
        let offered = |scope: Scope| -> Vec<TaskId> {
            state
                .tasks()
                .filter(|view| scope.includes(&state, view))
                .map(|view| view.id())
                .collect()
        };
        assert_eq!(offered(Scope::Unclaimed), vec![free]);
        assert_eq!(offered(Scope::Live).len(), 2);
    }

    fn commit(byte: u8) -> CommitId {
        let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
        CommitId::Git(text.parse().unwrap())
    }

    #[test]
    fn items_sorted_by_state_go_from_draft_to_cancelled_and_by_priority_within_a_state() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut clock = 2_000;
        let mut apply = |state: &mut State, body: EventBody| {
            clock += 1;
            fixture.apply(state, 0, clock, body)
        };
        for (title, to, priority) in [
            ("cancelled", TaskState::Cancelled, Priority::P0),
            ("done", TaskState::Done, Priority::P0),
            ("review", TaskState::Review, Priority::P1),
            ("active", TaskState::Active, Priority::P0),
            ("open, later", TaskState::Open, Priority::P2),
            ("open, soon", TaskState::Open, Priority::P1),
            ("draft", TaskState::Draft, Priority::P3),
        ] {
            let id = TaskId::from(apply(&mut state, create(title)).id());
            apply(&mut state, edit(id, Change::Priority(Some(priority))));
            apply(&mut state, moved(id, to));
        }
        // More urgent than `review`, but approved work comes after the work that waits for a verdict.
        apply(&mut state, define_agent("coder"));
        let merging = TaskId::from(apply(&mut state, create("merging")).id());
        apply(
            &mut state,
            edit(merging, Change::Priority(Some(Priority::P0))),
        );
        let session = apply(&mut state, start_session("coder", merging))
            .id()
            .into();
        apply(&mut state, moved(merging, TaskState::Review));
        apply(&mut state, submit_session(session, commit(1)));
        let sorted: Vec<String> = sorted_views(&state, Scope::Live, TaskOrder::State)
            .into_iter()
            .map(|view| view.title().to_string())
            .collect();
        assert_eq!(
            sorted,
            [
                "draft",
                "open, soon",
                "open, later",
                "active",
                "review",
                "merging",
                "done",
                "cancelled"
            ]
        );
    }

    #[test]
    fn items_are_sorted_by_priority_creation_or_merge() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut clock = 2_000;
        let mut apply = |state: &mut State, body: EventBody| {
            clock += 1;
            fixture.apply(state, 0, clock, body)
        };
        let mut add = |state: &mut State, title: &str, priority: Option<Priority>| {
            let id = TaskId::from(apply(state, create(title)).id());
            apply(state, edit(id, Change::Priority(priority)));
            id
        };
        let low = add(&mut state, "Low", Some(Priority::P2));
        let urgent = add(&mut state, "Urgent", Some(Priority::P0));
        let unprioritized = add(&mut state, "Unprioritized", None);
        let high = add(&mut state, "High", Some(Priority::P1));
        let sorted = |state: &State, order: TaskOrder| -> Vec<TaskId> {
            sorted_views(state, Scope::Live, order)
                .into_iter()
                .map(|view| view.id())
                .collect()
        };
        assert_eq!(
            sorted(&state, TaskOrder::Priority),
            [urgent, high, low, unprioritized]
        );
        assert_eq!(
            sorted(&state, TaskOrder::Created),
            [low, urgent, unprioritized, high]
        );
        apply(&mut state, merged(high, commit(1), commit(2)));
        apply(&mut state, merged(low, commit(3), commit(4)));
        assert_eq!(
            sorted(&state, TaskOrder::Merged),
            [high, low, urgent, unprioritized],
            "merged items in the order they went in, the rest by priority"
        );
        apply(&mut state, merged(high, commit(5), commit(6)));
        assert_eq!(
            sorted(&state, TaskOrder::Merged),
            [low, high, urgent, unprioritized],
            "by the latest merge"
        );
    }
}
