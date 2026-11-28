//! `wf item`: creating, showing, editing, moving and linking items.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use anyhow::{Context, bail};
use jiff::Timestamp;
use serde::Serialize;
use wf_core::crdt::SetChange;
use wf_core::event::{Change, EventBody, ItemCreated, ItemLinked, ItemMoved, ItemRef, Link};
use wf_core::id::{HashId, ItemId};
use wf_core::item::{Item, ItemEntry, ItemState, Merge, Priority};
use wf_core::policy::Field;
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
pub(crate) fn sorted_views(state: &State, scope: Scope, order: ItemOrder) -> Vec<ItemEntry<'_>> {
    let mut views: Vec<ItemEntry<'_>> = state
        .items()
        .filter(|view| scope.includes(state, view))
        .collect();
    views.sort_by(|first, second| match (first, second) {
        (ItemEntry::Live(first), ItemEntry::Live(second)) => compare_items(order, first, second),
        (ItemEntry::Live(_), ItemEntry::Archived(_)) => Ordering::Less,
        (ItemEntry::Archived(_), ItemEntry::Live(_)) => Ordering::Greater,
        (ItemEntry::Archived(first), ItemEntry::Archived(second)) => {
            (first.archived_at(), first.id()).cmp(&(second.archived_at(), second.id()))
        }
    });
    views
}

fn compare_items(order: ItemOrder, first: &Item, second: &Item) -> Ordering {
    let by_priority = |first: &Item, second: &Item| first.cmp_by_priority(second);
    match order {
        ItemOrder::Priority => by_priority(first, second),
        ItemOrder::Created => (first.created(), first.id()).cmp(&(second.created(), second.id())),
        ItemOrder::Merged => {
            let merged_at = |item: &Item| item.latest_merge().map(Merge::merged_at);
            match (merged_at(first), merged_at(second)) {
                (Some(first_at), Some(second_at)) => {
                    (first_at, first.id()).cmp(&(second_at, second.id()))
                }
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => by_priority(first, second),
            }
        }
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
    fn includes(self, state: &State, view: &ItemEntry<'_>) -> bool {
        match (self, view) {
            (Scope::Unclaimed, ItemEntry::Live(item)) => {
                state.holder(item.id(), &SessionRole::Work).is_none()
            }
            (Scope::Any, _)
            | (Scope::Live, ItemEntry::Live(_))
            | (Scope::Archived, ItemEntry::Archived(_)) => true,
            (Scope::Live | Scope::Unclaimed, ItemEntry::Archived(_))
            | (Scope::Archived, ItemEntry::Live(_)) => false,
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
) -> anyhow::Result<ItemId> {
    if mode == Mode::Scripted {
        bail!("missing {what}; pass an item id, or run at a terminal to pick one");
    }
    let state = workspace.state();
    let graph = state.dependency_graph();
    let choices = sorted_views(state, scope, ItemOrder::Priority)
        .into_iter()
        .map(|view| item_choice(&view::summary(state, &graph, view)))
        .collect();
    let picked = interactive::pick(what, choices)?;
    workspace.resolve_item(&picked)
}

pub(crate) fn choose_item(
    workspace: &Workspace,
    mode: Mode,
    given: Option<String>,
    scope: Scope,
) -> anyhow::Result<ItemId> {
    match given {
        Some(item) => workspace.resolve_item(&item),
        None => pick_item(workspace, mode, scope, "item"),
    }
}

/// Gives `new_item` the default priority when its type has priorities and none is set, as
/// `wf item add` presets it.
pub(crate) fn preset_priority(workspace: &Workspace, new_item: &mut NewItemDraft) {
    let has_priorities = workspace
        .state()
        .policy()
        .and_then(|document| document.policy.type_config(&new_item.item_type))
        .is_some_and(|config| config.allows_field(Field::Priority));
    if has_priorities && new_item.draft.priority.is_none() {
        new_item.draft.priority = Some(Priority::DEFAULT);
    }
}

/// Creates the item `new_item` describes, in the initial state of its type unless it says
/// another.
pub(crate) fn create_item(
    workspace: &mut Workspace,
    new_item: NewItemDraft,
) -> anyhow::Result<ItemId> {
    let draft = new_item.draft;
    let initial = workspace
        .state()
        .policy()
        .and_then(|document| document.policy.type_config(&new_item.item_type))
        .map(|config| config.initial);
    let state = new_item
        .state
        .or(initial)
        .with_context(|| format!("there is no item type `{}`", new_item.item_type))?;
    if let Some(recovery) = &draft.recovery {
        let policy = &workspace
            .state()
            .policy()
            .expect("a workforce has a policy")
            .policy;
        if policy.recovery_level(recovery).is_none() {
            let valid = OneOf::new(policy.recovery.iter().map(|level| &level.name));
            bail!("there is no recovery level `{recovery}`, so nothing was created; {valid}");
        }
    }
    let event = workspace.author_without_refresh(EventBody::ItemCreated(ItemCreated {
        item_type: new_item.item_type,
        title: draft.title,
        body: draft.body,
        priority: draft.priority,
        lane: draft.lane,
        labels: draft.labels.into_iter().collect(),
        requires: draft.requires.into_iter().collect(),
        review: draft.review,
        state,
    }))?;
    let id = ItemId::from(event.id());
    // The recovery level is no field of a new item, so that events keep their layout.
    if let Some(recovery) = draft.recovery {
        workspace.author_without_refresh(EventBody::ItemEdited(wf_core::event::ItemEdited {
            item: id,
            changes: vec![Change::RecoveryLevel(Some(recovery))],
        }))?;
    }
    workspace.refresh()?;
    Ok(id)
}

pub(super) fn item(
    json: bool,
    mode: Mode,
    command: ItemCommand,
    workspace: &mut Workspace,
) -> anyhow::Result<()> {
    match command {
        ItemCommand::Add(args) => {
            let wants_editor = args.edit || (args.title.is_none() && mode == Mode::Interactive);
            if args.title.is_none() && !wants_editor {
                bail!("missing --title; run at a terminal to write the item in your editor");
            }
            let mut new_item = NewItemDraft {
                item_type: args.item_type,
                state: args.draft.then_some(ItemState::Draft),
                draft: Draft {
                    title: args.title.unwrap_or_default(),
                    body: args.body.unwrap_or_default(),
                    priority: args.priority,
                    lane: args.lane,
                    labels: args.labels.into_iter().collect(),
                    requires: args.requires.into_iter().collect(),
                    review: args.review,
                    recovery: args.recovery,
                },
            };
            preset_priority(workspace, &mut new_item);
            if wants_editor {
                new_item =
                    edit_until_valid(&new_item.to_markdown()?, ".md", NewItemDraft::from_markdown)?;
            }
            let id = create_item(workspace, new_item)?;
            let state = workspace.state();
            let graph = state.dependency_graph();
            let created = view::summary(state, &graph, state.item(id).expect("just created"));
            emit(json, &created, |created| {
                format!(
                    "created #{}\n{}",
                    created.id.short(),
                    render::item_list(std::slice::from_ref(created))
                )
            })
        }
        ItemCommand::List(args) => {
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
            let entries: Vec<ItemSummary> = views
                .into_iter()
                .map(|view| view::summary(state, &graph, view))
                .filter(|summary| passes_filters(summary, &args.filters, dispatchable.as_ref()))
                .collect();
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
        ItemCommand::Search(args) => search(json, workspace, args),
        ItemCommand::Show { item } => {
            let id = choose_item(workspace, mode, item, Scope::Any)?;
            show(json, mode, workspace, id)
        }
        ItemCommand::Edit(args) => edit(json, mode, workspace, args),
        ItemCommand::Check(args) => check(json, workspace, args),
        ItemCommand::Open(args) => move_items(json, mode, workspace, args, ItemState::Open),
        ItemCommand::Draft(args) => move_items(json, mode, workspace, args, ItemState::Draft),
        ItemCommand::Done(args) => move_items(json, mode, workspace, args, ItemState::Done),
        ItemCommand::Cancel { item, note } => {
            let args = ItemMoveArgs {
                items: item.into_iter().collect(),
                note,
            };
            move_items(json, mode, workspace, args, ItemState::Cancelled)
        }
        ItemCommand::Link(args) => link(json, mode, workspace, args),
        ItemCommand::Diff { item, at, git_args } => {
            // `--json` after the item is wf's, not git's, though clap passes it on.
            let (json_flags, mut git_args): (Vec<String>, Vec<String>) =
                git_args.into_iter().partition(|arg| arg == "--json");
            // Clap takes a leading `--` (`wf item diff k3f -- src/`) for itself; git needs it.
            if git_args.first().is_some_and(|arg| !arg.starts_with('-')) {
                git_args.insert(0, "--".to_string());
            }
            let json = json || !json_flags.is_empty();
            let mode = if json { Mode::Scripted } else { mode };
            let id = choose_item(workspace, mode, item, Scope::Live)?;
            match at {
                Some(comment) => diff_at(json, workspace, id, &comment),
                None => diff(json, mode, workspace, id, &git_args),
            }
        }
        ItemCommand::Checkout { item } => checkout(json, mode, workspace, item),
        ItemCommand::Path { item } => path(json, mode, workspace, item),
        ItemCommand::Archive {
            done: archive_done,
            cancelled,
            ..
        } if archive_done || cancelled => {
            let states: Vec<ItemState> = [
                (archive_done, ItemState::Done),
                (cancelled, ItemState::Cancelled),
            ]
            .into_iter()
            .filter_map(|(wanted, state)| wanted.then_some(state))
            .collect();
            archive_finished(json, workspace, &states)
        }
        ItemCommand::Archive { item, .. } => {
            let id = choose_item(workspace, mode, item, Scope::Live)?;
            let event = workspace.author(EventBody::ItemArchived(ItemRef { item: id }))?;
            done(json, format!("archived #{}", id.short()), &event, Some(id))
        }
        ItemCommand::Unarchive { item } => {
            let id = choose_item(workspace, mode, item, Scope::Archived)?;
            let event = workspace.author(EventBody::ItemUnarchived(ItemRef { item: id }))?;
            done(
                json,
                format!("unarchived #{}", id.short()),
                &event,
                Some(id),
            )
        }
    }
}

#[derive(Serialize)]
struct Moved {
    message: String,
    /// One `ItemMoved` event per item moved, in the order of `items`.
    events: Vec<String>,
    items: Vec<String>,
    /// Items that were in the state already, so nothing was written for them.
    unchanged: Vec<String>,
}

/// What the verb for moving an item to `state` says it did.
fn moved_verb(state: ItemState) -> &'static str {
    match state {
        ItemState::Draft => "held back",
        ItemState::Open => "opened",
        ItemState::Active => "made active",
        ItemState::Review => "put in review",
        ItemState::Done => "done",
        ItemState::Cancelled => "cancelled",
    }
}

/// Moves each of `args.items`, or one picked at a terminal, to `to`. Every item is checked before
/// anything is written, so a typo moves none of them.
fn move_items(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: ItemMoveArgs,
    to: ItemState,
) -> anyhow::Result<()> {
    let ids: Vec<ItemId> = if args.items.is_empty() {
        vec![choose_item(workspace, mode, None, Scope::Live)?]
    } else {
        let mut ids = Vec::new();
        for item in &args.items {
            let id = workspace.resolve_item(item)?;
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
            let ItemEntry::Live(live) = state.item(*id).expect("resolved ids exist") else {
                bail!("#{} is archived; unarchive it first", id.short());
            };
            if live.state() == to {
                unchanged.push(*id);
                continue;
            }
            let probe = EventBody::ItemMoved(ItemMoved {
                item: *id,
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
        let event = workspace.author(EventBody::ItemMoved(ItemMoved {
            item: *id,
            to,
            by_session: None,
            because,
        }))?;
        events.push(event.id().to_string());
    }
    let list = |ids: &[ItemId]| {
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
    states: &[ItemState],
) -> anyhow::Result<()> {
    let ids: Vec<ItemId> = {
        let state = workspace.state();
        sorted_views(state, Scope::Live, ItemOrder::Priority)
            .into_iter()
            .filter(|view| states.contains(&view.state()))
            .map(|view| view.id())
            .collect()
    };
    let mut events = Vec::with_capacity(ids.len());
    for id in &ids {
        let event = workspace.author(EventBody::ItemArchived(ItemRef { item: *id }))?;
        events.push(event.id().to_string());
    }
    let which = states
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" or ");
    let message = match ids.len() {
        0 => format!("nothing to archive: no live item is {which}"),
        count => format!(
            "archived {count} {}: {}",
            if count == 1 { "item" } else { "items" },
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

fn show(json: bool, mode: Mode, workspace: &Workspace, id: ItemId) -> anyhow::Result<()> {
    let state = workspace.state();
    match state.item(id).expect("resolved ids exist") {
        ItemEntry::Archived(stub) => {
            let graph = state.dependency_graph();
            let shown = ArchivedShown {
                summary: view::summary(state, &graph, ItemEntry::Archived(stub)),
                archived_at: view::timestamp(stub.archived_at()),
                note: "archived: body and discussion load from the log on demand; `wf item unarchive` restores the item",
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
        ItemEntry::Live(item) => {
            let events = workspace.item_events(&[id])?;
            let mut detail = view::item_detail(
                state,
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
            emit_paged(json, mode, &detail, render::item_detail)
        }
    }
}

fn edit(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: ItemEditArgs,
) -> anyhow::Result<()> {
    let id = choose_item(workspace, mode, args.item.clone(), Scope::Live)?;
    let changes = {
        let state = workspace.state();
        let ItemEntry::Live(item) = state.item(id).expect("resolved ids exist") else {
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
        if wants_editor {
            draft = edit_until_valid(&draft.to_markdown()?, ".md", Draft::from_markdown)?;
        }
        draft.changes(item)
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
    let event = workspace.author(EventBody::ItemEdited(wf_core::event::ItemEdited {
        item: id,
        changes,
    }))?;
    done(json, format!("edited #{}", id.short()), &event, Some(id))
}

fn check(json: bool, workspace: &mut Workspace, args: ItemCheckArgs) -> anyhow::Result<()> {
    let id = workspace.resolve_item(&args.item)?;
    let ticked = !args.remove;
    let (changes, message) = {
        let ItemEntry::Live(item) = workspace.state().item(id).expect("resolved ids exist") else {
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
    let event = workspace.author(EventBody::ItemEdited(wf_core::event::ItemEdited {
        item: id,
        changes,
    }))?;
    done(json, message, &event, Some(id))
}

/// Refuses a `--type` or `--lane` that no item can have, instead of listing nothing.
fn check_list_filters(state: &State, args: &ItemFilterArgs) -> anyhow::Result<()> {
    let policy = &state.policy().expect("a workforce has a policy").policy;
    if let Some(name) = &args.item_type
        && policy.type_config(name).is_none()
    {
        bail!(
            "there is no item type `{name}`; {}",
            OneOf::new(policy.types.keys())
        );
    }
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
    filters: &ItemFilterArgs,
) -> anyhow::Result<Option<BTreeSet<ItemId>>> {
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
    filters: &ItemFilterArgs,
    dispatchable: Option<&BTreeSet<ItemId>>,
) -> bool {
    filters
        .item_type
        .as_ref()
        .is_none_or(|wanted| summary.item_type == wanted.as_str())
        && (filters.state.is_empty() || filters.state.contains(&summary.state))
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
}

fn search(json: bool, workspace: &Workspace, args: ItemSearchArgs) -> anyhow::Result<()> {
    let state = workspace.state();
    check_list_filters(state, &args.filters)?;
    let query = Query::parse(&args.query.join(" "), SearchedText::FullText)
        .context("give at least one word to search for")?;
    let dispatchable = dispatchable_items(workspace, &args.filters)?;
    let comment_texts = view::comment_texts(&workspace.events()?);
    let graph = state.dependency_graph();
    let hits: Vec<SearchHitView> = search_state(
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
    .filter(|hit| passes_filters(&hit.item, &args.filters, dispatchable.as_ref()))
    .collect();
    emit(json, &hits, |hits| render::search_hits(hits))
}

fn link(
    json: bool,
    mode: Mode,
    workspace: &mut Workspace,
    args: ItemLinkArgs,
) -> anyhow::Result<()> {
    let id = choose_item(workspace, mode, args.item, Scope::Live)?;
    let (link, message) = if let Some(target) = args.depends_on {
        depends_on(id, workspace.resolve_item(&target)?)
    } else if let Some(target) = args.remove_depends_on {
        remove_depends_on(workspace, id, workspace.resolve_item(&target)?)?
    } else if let Some(target) = args.supersedes {
        supersedes(id, workspace.resolve_item(&target)?)
    } else if mode == Mode::Scripted {
        bail!("missing link; pass --depends-on, --remove-depends-on or --supersedes");
    } else {
        match pick_link_action()? {
            LinkAction::DependsOn => {
                let target = pick_item(workspace, mode, Scope::Live, "item to depend on")?;
                depends_on(id, target)
            }
            LinkAction::RemoveDependsOn => {
                let target = pick_dependency(workspace, id)?;
                remove_depends_on(workspace, id, target)?
            }
            LinkAction::Supersedes => supersedes(
                id,
                pick_item(workspace, mode, Scope::Live, "item to supersede")?,
            ),
        }
    };
    let event = workspace.author(EventBody::ItemLinked(ItemLinked { item: id, link }))?;
    done(json, message, &event, Some(id))
}

/// What `wf item link` can do, when the picker asks.
#[derive(Clone, Copy)]
enum LinkAction {
    DependsOn,
    RemoveDependsOn,
    Supersedes,
}

impl LinkAction {
    const ALL: [LinkAction; 3] = [
        LinkAction::DependsOn,
        LinkAction::RemoveDependsOn,
        LinkAction::Supersedes,
    ];

    fn label(self) -> &'static str {
        match self {
            LinkAction::DependsOn => "depends on",
            LinkAction::RemoveDependsOn => "no longer depends on",
            LinkAction::Supersedes => "supersedes",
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

fn depends_on(id: ItemId, target: ItemId) -> (Link, String) {
    (
        Link::DependsOn(SetChange::Add(target)),
        format!("#{} now depends on #{}", id.short(), target.short()),
    )
}

fn remove_depends_on(
    workspace: &Workspace,
    id: ItemId,
    target: ItemId,
) -> anyhow::Result<(Link, String)> {
    let removal = match workspace.state().item(id).expect("resolved ids exist") {
        ItemEntry::Live(item) => item.depends_on().removal(&target),
        ItemEntry::Archived(_) => bail!("#{} is archived; unarchive it first", id.short()),
    };
    Ok((
        Link::DependsOn(removal),
        format!("#{} no longer depends on #{}", id.short(), target.short()),
    ))
}

fn supersedes(id: ItemId, target: ItemId) -> (Link, String) {
    (
        Link::Supersedes(target),
        format!("#{} supersedes #{}", id.short(), target.short()),
    )
}

fn pick_dependency(workspace: &Workspace, id: ItemId) -> anyhow::Result<ItemId> {
    let state = workspace.state();
    let graph = state.dependency_graph();
    let ItemEntry::Live(item) = state.item(id).expect("resolved ids exist") else {
        bail!("#{} is archived; unarchive it first", id.short());
    };
    let choices = item
        .depends_on()
        .values()
        .filter_map(|dependency| state.item(*dependency))
        .map(|view| item_choice(&view::summary(state, &graph, view)))
        .collect();
    workspace.resolve_item(&interactive::pick("dependency", choices)?)
}

#[cfg(test)]
mod tests {
    use wf_core::session::CommitId;
    use wf_core::testing::{Fixture, create, define_agent, edit, merged, start_session};

    use super::*;

    #[test]
    fn the_start_picker_leaves_out_an_item_with_a_live_session() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        let busy = ItemId::from(
            fixture
                .apply(&mut state, 0, 2_001, create("task", "Busy"))
                .id(),
        );
        let free = ItemId::from(
            fixture
                .apply(&mut state, 0, 2_002, create("task", "Free"))
                .id(),
        );
        fixture.apply(&mut state, 0, 3_000, start_session("coder", busy));
        let offered = |scope: Scope| -> Vec<ItemId> {
            state
                .items()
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
    fn items_are_sorted_by_priority_creation_or_merge() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut clock = 2_000;
        let mut apply = |state: &mut State, body: EventBody| {
            clock += 1;
            fixture.apply(state, 0, clock, body)
        };
        let mut add = |state: &mut State, title: &str, priority: Option<Priority>| {
            let id = ItemId::from(apply(state, create("task", title)).id());
            apply(state, edit(id, Change::Priority(priority)));
            id
        };
        let low = add(&mut state, "Low", Some(Priority::P2));
        let urgent = add(&mut state, "Urgent", Some(Priority::P0));
        let unprioritized = add(&mut state, "Unprioritized", None);
        let high = add(&mut state, "High", Some(Priority::P1));
        let sorted = |state: &State, order: ItemOrder| -> Vec<ItemId> {
            sorted_views(state, Scope::Live, order)
                .into_iter()
                .map(|view| view.id())
                .collect()
        };
        assert_eq!(
            sorted(&state, ItemOrder::Priority),
            [urgent, high, low, unprioritized]
        );
        assert_eq!(
            sorted(&state, ItemOrder::Created),
            [low, urgent, unprioritized, high]
        );
        apply(&mut state, merged(high, commit(1), commit(2)));
        apply(&mut state, merged(low, commit(3), commit(4)));
        assert_eq!(
            sorted(&state, ItemOrder::Merged),
            [high, low, urgent, unprioritized],
            "merged items in the order they went in, the rest by priority"
        );
        apply(&mut state, merged(high, commit(5), commit(6)));
        assert_eq!(
            sorted(&state, ItemOrder::Merged),
            [low, high, urgent, unprioritized],
            "by the latest merge"
        );
    }
}
