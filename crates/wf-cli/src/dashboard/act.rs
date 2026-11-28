//! Carrying out what the keys of the dashboard ask of the workforce: the same events the commands
//! write, without their output, which would draw over the dashboard.

use anyhow::{anyhow, bail};
use crossterm::clipboard::CopyToClipboard;
use ratatui::DefaultTerminal;
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use std::collections::BTreeSet;

use tui_input::Input;
use wf_core::crdt::{AddWinsSet, SetChange};
use wf_core::event::{
    Change, CommentKind, Commented, EventBody, ItemEdited, ItemMoved, MentionsRead,
};
use wf_core::id::{CommentId, HashId, ItemId, SessionId};
use wf_core::item::{Item, ItemEntry, ItemState, Priority};
use wf_core::name::{AgentName, Label, LaneName, Requirement, TypeName};
use wf_core::policy::{Field as PolicyField, Policy, TypeConfig};
use wf_core::session::{CommitId, SessionRole, Verdict};
use wf_core::state::State;
use wf_harness::Permission;

use super::app::{
    Choice, Effect, Field, HeldBy, Inherited, ItemChange, Member, Prompt, Request, Set, SetInput,
    Starter, Toggled, Written,
};
use super::diff::LineComment;
use crate::commands::{
    create_item, edit_in_editor, edit_until_valid, item_work, preset_priority, resolving,
    write_verdict,
};
use crate::draft::{Draft, NewItemDraft};
use crate::view::TargetFollowed;
use crate::workspace::{Movable, Workspace};

/// What is written above this line in `$EDITOR` counts; what is below is there to read.
const SCISSORS: &str = "--- wf: everything below this line is left out ---";

/// What the footer says of `text` put on the clipboard. The terminal says nothing of whether it
/// took it.
fn copied(text: &str) -> String {
    match text.chars().count() {
        1 => "copied 1 character".to_owned(),
        count => format!("copied {count} characters"),
    }
}

/// What carrying out an effect came to.
pub enum Outcome {
    /// The loop ends.
    Quit,
    /// What it did, to say so.
    Did(String),
    /// What a change of `items` did, to say so; they are marked no more.
    Changed { items: Vec<ItemId>, what: String },
    /// Something to pick or answer before it can be done.
    Ask(Prompt),
    /// A comment on lines written in `$EDITOR`, a draft of the review of `item` in place of the
    /// draft `replacing`.
    Drafted {
        item: ItemId,
        comment: LineComment,
        replacing: Option<usize>,
    },
    /// The first `posted` drafts of the review of `item` were posted, then it failed with `error`.
    ReviewFailed {
        item: ItemId,
        posted: usize,
        error: anyhow::Error,
    },
    /// The review of `item` was sent with the comments on lines drafted for it, as `what` says.
    Reviewed { item: ItemId, what: String },
}

/// Carries out `effect`.
pub fn carry_out(
    effect: Effect,
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
) -> anyhow::Result<Outcome> {
    match effect {
        Effect::Quit => Ok(Outcome::Quit),
        Effect::Copy(text) => {
            execute!(
                std::io::stdout(),
                CopyToClipboard::to_clipboard_from(text.as_bytes())
            )?;
            Ok(Outcome::Did(copied(&text)))
        }
        Effect::ChooseStart { item } => {
            Ok(Outcome::Ask(Prompt::Choose(starters(workspace, item)?)))
        }
        Effect::ChooseField { items } => Ok(Outcome::Ask(Prompt::Choose(fields(
            workspace.state(),
            &items,
        )?))),
        Effect::ChooseWorkAt { item } => {
            let events = workspace.item_events(&[item])?;
            Ok(Outcome::Ask(Prompt::Choose(comments_with_work(
                workspace.state(),
                &events,
                item,
            )?)))
        }
        Effect::AddItem => add_item(workspace, terminal).map(Outcome::Did),
        Effect::Edit { items, field } => edit(workspace, terminal, &items, field),
        Effect::Change { items, change } => {
            let what = change_items(workspace, &items, &change)?;
            Ok(Outcome::Changed { items, what })
        }
        Effect::Approve {
            item,
            reviewed,
            comments,
        } => {
            let commit = submitted(workspace.state(), item, reviewed)?;
            let mut sink = WorkspaceSink {
                workspace,
                item,
                commit,
                overruled: 0,
            };
            let sent = send_review(&mut sink, &comments, &[], Verdict::Approve);
            reviewed_or_failed(sent, item, || {
                format!(
                    "approved #{}{}{}",
                    item.short(),
                    with(&comments),
                    resolving(sink.overruled)
                )
            })
        }
        Effect::RequestChanges {
            item,
            reviewed,
            comments,
        } => request_changes(workspace, terminal, item, reviewed, &comments),
        Effect::LineCommentInEditor {
            item,
            mut comment,
            then,
        } => {
            let quote: String = comment
                .lines
                .quote
                .lines()
                .map(|line| format!("    {line}\n"))
                .collect();
            let template = format!(
                "{}\n{SCISSORS}\nYour {} on {} of #{}:\n\n{quote}",
                comment.text,
                comment.kind.label(),
                comment.lines.location(),
                item.short()
            );
            let text = suspended(terminal, || edit_in_editor(&template, ".md"))??;
            comment.text = above_scissors(&text);
            if comment.text.is_empty() {
                return Ok(Outcome::Did("nothing written".to_owned()));
            }
            match then {
                Written::Post => post_line_comment(workspace, item, comment).map(Outcome::Did),
                Written::Draft { replacing } => Ok(Outcome::Drafted {
                    item,
                    comment,
                    replacing,
                }),
            }
        }
        Effect::PostLineComment { item, comment } => {
            post_line_comment(workspace, item, comment).map(Outcome::Did)
        }
        Effect::StartSession { item, agent } => {
            start_agent(workspace, item, agent).map(Outcome::Did)
        }
        Effect::StopSession { session } => stop_session(workspace, session).map(Outcome::Did),
        Effect::Comment { item, text } => comment(workspace, item, text).map(Outcome::Did),
        Effect::CommentInEditor { item, text } => {
            comment_in_editor(workspace, terminal, item, text).map(Outcome::Did)
        }
        Effect::Permit { request, answer } => permit(workspace, request, answer).map(Outcome::Did),
        Effect::MarkMentionsRead { item, up_to } => {
            mark_mentions_read(workspace, item, up_to).map(Outcome::Did)
        }
        Effect::Resolve {
            item,
            blocker,
            text,
        } => resolve(workspace, item, blocker, text).map(Outcome::Did),
        Effect::ResolveInEditor {
            item,
            blocker,
            text,
        } => resolve_in_editor(workspace, terminal, item, blocker, text).map(Outcome::Did),
        Effect::PageDiff { item } => page_diff(workspace, terminal, item).map(Outcome::Did),
        Effect::OpenPullRequest { url } => open_in_browser(&url).map(Outcome::Did),
    }
}

/// The agents of the principal of this machine, the policy's default agent first. A draft can be
/// released for the dispatcher too, which comes first. An item that a live session holds is
/// refused right away, before a starter is picked for nothing, unless the daemon could take it
/// over: whether its device is gone, the daemon answers.
fn starters(workspace: &Workspace, item: ItemId) -> anyhow::Result<Choice> {
    let state = workspace.state();
    state.ensure_takeable(item, &SessionRole::Work, workspace.device_key())?;
    let draft = matches!(
        state.item(item),
        Some(ItemEntry::Live(live)) if live.state() == ItemState::Draft
    );
    let principal = workspace.principal();
    let default = state
        .policy()
        .and_then(|stored| stored.policy.default_agent.clone());
    let mut agents: Vec<AgentName> = state
        .agents()
        .filter(|(id, _)| id.principal == principal)
        .map(|(id, _)| id.name.clone())
        .collect();
    agents.sort_by_key(|agent| Some(agent) != default.as_ref());
    if agents.is_empty() && !draft {
        bail!("you have no agents; add one with `wf agent add`");
    }
    let starters = draft
        .then_some(Starter::Dispatcher)
        .into_iter()
        .chain(agents.into_iter().map(Starter::Agent))
        .collect();
    Ok(Choice::Start {
        item,
        starters,
        index: 0,
    })
}

/// The states a principal moves an item to, in the order they are offered. `active` and
/// `review` are the runner's.
const MOVABLE: [ItemState; 4] = [
    ItemState::Draft,
    ItemState::Open,
    ItemState::Done,
    ItemState::Cancelled,
];

/// Why the principal cannot move `live` to `to`, if they cannot: it is there already, its type
/// does not use the state, or the state is `open` while a work session holds it, which waits
/// until none does.
fn unmovable(state: &State, live: &Item, config: &TypeConfig, to: ItemState) -> Option<String> {
    if to == live.state() {
        return Some(format!("already {to}"));
    }
    if !MOVABLE.contains(&to) {
        return Some(format!("only its sessions move it to {to}"));
    }
    if !config.uses(to) {
        return Some(format!("a {} is never {to}", live.item_type()));
    }
    if to == ItemState::Open && state.holder(live.id(), &SessionRole::Work).is_some() {
        return Some("held by a session".to_owned());
    }
    None
}

/// What an item can be given for a field: the options, and the one it has, if it is one of them.
struct Offer<T> {
    options: Vec<T>,
    current: Option<T>,
}

/// The options of a choice for `items`, each offered what `offer` gives it: those any of them
/// can take, in the order they are first offered; and the one to start on, the one all of them
/// have, else the first. Fails when none of them can take any, with why.
fn united<T: Clone + PartialEq>(
    items: &[ItemId],
    offer: impl Fn(ItemId) -> Result<Offer<T>, String>,
) -> anyhow::Result<(Vec<T>, usize)> {
    let mut offers = Vec::new();
    let mut refusals = Vec::new();
    for &item in items {
        match offer(item) {
            Ok(offered) => offers.push(offered),
            Err(why) => refusals.push(format!("#{}: {why}", item.short())),
        }
    }
    if offers.is_empty() {
        bail!("{}", refusals.join("; "));
    }
    let mut options: Vec<T> = Vec::new();
    for option in offers.iter().flat_map(|offered| &offered.options) {
        if !options.contains(option) {
            options.push(option.clone());
        }
    }
    let first = &offers[0].current;
    let index = match first {
        Some(current) if offers.iter().all(|offered| offered.current == *first) => {
            position(&options, current)
        }
        Some(_) | None => 0,
    };
    Ok((options, index))
}

/// The states `item` can be moved to, of [`MOVABLE`].
fn state_offer(state: &State, item: ItemId) -> Result<Offer<ItemState>, String> {
    let live = live_or_why(state, item)?;
    let config = type_config(state, live)?;
    let options: Vec<ItemState> = MOVABLE
        .into_iter()
        .filter(|to| unmovable(state, live, config, *to).is_none())
        .collect();
    if options.is_empty() {
        return Err(format!(
            "a {} that is {} cannot be moved",
            live.item_type(),
            live.state()
        ));
    }
    Ok(Offer {
        options,
        current: None,
    })
}

/// The states the principal can move any of `items` to, less where each is.
fn states(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let (mut states, index) = united(items, |item| state_offer(state, item))?;
    states.sort_by_key(|to| position(&MOVABLE, to));
    Ok(Choice::State {
        items: items.to_vec(),
        states,
        index,
    })
}

/// The comments of `item` that show the work at a snapshot ([`State::comment_snapshot`]), the
/// newest first, each with who wrote it and the first line of its text, read from `events`.
pub(super) fn comments_with_work(
    state: &State,
    events: &[wf_core::event::Event],
    item: ItemId,
) -> anyhow::Result<Choice> {
    let live = live(state, item)?;
    let first_line = |comment: CommentId| {
        events
            .iter()
            .find(|event| CommentId::from(event.id()) == comment)
            .and_then(|event| {
                let EventBody::Commented(commented) = &event.content.body else {
                    return None;
                };
                commented.text.lines().next()
            })
            .unwrap_or_default()
            .to_owned()
    };
    let mut shown: Vec<(&CommentId, &wf_core::item::Comment)> = live
        .comments()
        .iter()
        .filter(|(comment, _)| state.comment_snapshot(item, **comment).is_some())
        .collect();
    shown.sort_by_key(|(comment, folded)| std::cmp::Reverse((folded.at, **comment)));
    if shown.is_empty() {
        bail!(
            "no comment of #{} shows work: only those by its work sessions, and answers to \
             their blockers, do",
            item.short()
        );
    }
    let comments = shown
        .into_iter()
        .map(|(comment, folded)| {
            let label = format!(
                "{}  {}  {}",
                comment.short(),
                state.actor_label(&folded.by),
                first_line(*comment)
            );
            (*comment, label)
        })
        .collect();
    Ok(Choice::WorkAt {
        item,
        comments,
        index: 0,
    })
}

/// The item `item`, while it is live.
fn live(state: &State, item: ItemId) -> anyhow::Result<&Item> {
    live_or_why(state, item).map_err(|why| anyhow!("#{} is {why}", item.short()))
}

/// The item `item`, while it is live; else whether it is gone or archived.
fn live_or_why(state: &State, item: ItemId) -> Result<&Item, String> {
    match state.item(item).ok_or("gone")? {
        ItemEntry::Live(live) => Ok(live),
        ItemEntry::Archived(_) => Err("archived".to_owned()),
    }
}

fn policy(state: &State) -> &Policy {
    &state.policy().expect("a workforce has a policy").policy
}

fn type_config<'a>(state: &'a State, live: &Item) -> Result<&'a TypeConfig, String> {
    policy(state)
        .type_config(live.item_type())
        .ok_or_else(|| format!("no item type `{}` in the policy", live.item_type()))
}

/// Why `live` cannot have `field`, if its type does not have it.
fn not_allowed(config: &TypeConfig, live: &Item, field: PolicyField) -> Option<String> {
    (!config.allows_field(field))
        .then(|| format!("a {} has no {}", live.item_type(), policy_field_name(field)))
}

fn policy_field_name(field: PolicyField) -> &'static str {
    match field {
        PolicyField::Priority => "priority",
        PolicyField::Labels => "labels",
        PolicyField::Requires => "requirements",
    }
}

/// The edit menu of `items`: each field with what it is now, or `differs` where they differ. The
/// title and body are edited one item at a time.
pub(super) fn fields(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let fields: Vec<Field> = match items {
        [_] => Field::ALL.to_vec(),
        _ => Field::ALL
            .into_iter()
            .filter(|field| *field != Field::Text)
            .collect(),
    };
    let (values, _) = united(items, |item| {
        Ok(Offer {
            options: vec![field_values(state, item, &fields)?],
            current: None,
        })
    })?;
    let shown = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            let first = &values[0][index];
            let value = if values.iter().all(|values| values[index] == *first) {
                first.clone()
            } else {
                "differs".to_owned()
            };
            (*field, value)
        })
        .collect();
    Ok(Choice::Field {
        items: items.to_vec(),
        fields: shown,
        index: 0,
    })
}

/// What each of `fields` of `item` is now.
fn field_values(state: &State, item: ItemId, fields: &[Field]) -> Result<Vec<String>, String> {
    let live = live_or_why(state, item)?;
    let config = type_config(state, live)?;
    let of_type = |level: Option<String>| {
        Inherited {
            item_type: live.item_type().clone(),
            level,
        }
        .describe()
    };
    let listed = |values: Vec<String>| {
        if values.is_empty() {
            "—".to_owned()
        } else {
            values.join(", ")
        }
    };
    let unless_allowed = |field: PolicyField, value: String| {
        if config.allows_field(field) {
            value
        } else {
            format!("a {} has none", live.item_type())
        }
    };
    let value = |field: Field| match field {
        Field::Text => "in $EDITOR".to_owned(),
        Field::State => live.state().to_string(),
        Field::Priority => unless_allowed(
            PolicyField::Priority,
            live.priority()
                .map_or_else(|| "—".to_owned(), |priority| priority.to_string()),
        ),
        Field::Lane => live.lane().map_or_else(
            || of_type(Some(config.lane.to_string())),
            ToString::to_string,
        ),
        Field::Review => live.review_level().map_or_else(
            || of_type(config.review.as_ref().map(ToString::to_string)),
            ToString::to_string,
        ),
        Field::Recovery => live.recovery_level().map_or_else(
            || of_type(config.recovery.as_ref().map(ToString::to_string)),
            ToString::to_string,
        ),
        Field::Labels => unless_allowed(
            PolicyField::Labels,
            listed(live.labels().values().map(ToString::to_string).collect()),
        ),
        Field::Requires => unless_allowed(
            PolicyField::Requires,
            listed(live.requires().values().map(ToString::to_string).collect()),
        ),
    };
    Ok(fields.iter().map(|field| value(*field)).collect())
}

/// Asks for the new value of `field` of `items`, or for the title and body of one, edits them
/// in `$EDITOR`.
fn edit(
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
    items: &[ItemId],
    field: Field,
) -> anyhow::Result<Outcome> {
    match asked(workspace.state(), items, field)? {
        Some(prompt) => Ok(Outcome::Ask(prompt)),
        None => match items {
            [item] => edit_item(workspace, terminal, *item).map(Outcome::Did),
            _ => bail!("the title and body are edited one item at a time"),
        },
    }
}

/// What asks for the new value of `field` of `items`: a choice, or the set input. `None` for
/// the title and body, which are written in `$EDITOR`.
pub(super) fn asked(
    state: &State,
    items: &[ItemId],
    field: Field,
) -> anyhow::Result<Option<Prompt>> {
    Ok(Some(match field {
        Field::Text => return Ok(None),
        Field::State => Prompt::Choose(states(state, items)?),
        Field::Priority => Prompt::Choose(priorities(state, items)?),
        Field::Lane => Prompt::Choose(lanes(state, items)?),
        Field::Review => Prompt::Choose(review_levels(state, items)?),
        Field::Recovery => Prompt::Choose(recovery_levels(state, items)?),
        Field::Labels => Prompt::Set(labels(state, items)?),
        Field::Requires => Prompt::Set(requirements(state, items)?),
    }))
}

/// The priorities, and none, starting on the items' when they have the same.
fn priorities(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let (priorities, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
        if let Some(why) = not_allowed(type_config(state, live)?, live, PolicyField::Priority) {
            return Err(why);
        }
        Ok(Offer {
            options: vec![
                Some(Priority::P0),
                Some(Priority::P1),
                Some(Priority::P2),
                Some(Priority::P3),
                None,
            ],
            current: Some(live.priority()),
        })
    })?;
    Ok(Choice::Priority {
        items: items.to_vec(),
        priorities,
        index,
    })
}

/// The lanes of the policy, starting on the items' when they are in the same.
fn lanes(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let policy = policy(state);
    let (lanes, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
        Ok(Offer {
            options: policy.lanes.keys().cloned().collect(),
            current: live.effective_lane(policy).cloned(),
        })
    })?;
    Ok(Choice::Lane {
        items: items.to_vec(),
        lanes,
        index,
    })
}

/// What `item` has of its type for a level, as `level` reads it from its type's config.
fn inherited<T: Clone>(
    state: &State,
    item: ItemId,
    level: impl Fn(&TypeConfig) -> &Option<T>,
) -> Option<Inherited<T>> {
    let live = live_or_why(state, item).ok()?;
    let config = type_config(state, live).ok()?;
    Some(Inherited {
        item_type: live.item_type().clone(),
        level: level(config).clone(),
    })
}

/// What all `items` have of their types for a level; `None` when they have different.
fn shared<T: Clone + PartialEq>(
    state: &State,
    items: &[ItemId],
    level: impl Fn(&TypeConfig) -> &Option<T>,
) -> Option<Inherited<T>> {
    let mut each = items
        .iter()
        .filter_map(|item| inherited(state, *item, &level));
    let first = each.next()?;
    each.all(|other| other == first).then_some(first)
}

/// The types' review level, then those of the policy, starting on the items' when they have the
/// same.
fn review_levels(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let (levels, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
        Ok(Offer {
            options: std::iter::once(None)
                .chain(
                    policy(state)
                        .review
                        .iter()
                        .map(|level| Some(level.name.clone())),
                )
                .collect(),
            current: Some(live.review_level().cloned()),
        })
    })?;
    Ok(Choice::Review {
        items: items.to_vec(),
        index,
        levels,
        of_type: shared(state, items, |config| &config.review),
    })
}

/// The types' recovery level, then those of the policy, starting on the items' when they have
/// the same.
fn recovery_levels(state: &State, items: &[ItemId]) -> anyhow::Result<Choice> {
    let (levels, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
        Ok(Offer {
            options: std::iter::once(None)
                .chain(
                    policy(state)
                        .recovery
                        .iter()
                        .map(|level| Some(level.name.clone())),
                )
                .collect(),
            current: Some(live.recovery_level().cloned()),
        })
    })?;
    Ok(Choice::Recovery {
        items: items.to_vec(),
        index,
        levels,
        of_type: shared(state, items, |config| &config.recovery),
    })
}

/// Where `value` is among `options`; the first when it is not.
fn position<T: PartialEq>(options: &[T], value: &T) -> usize {
    options
        .iter()
        .position(|option| option == value)
        .unwrap_or_default()
}

/// Those of `items` whose type has `field`; fails when none has, with why for each.
fn having<'a>(
    state: &'a State,
    items: &[ItemId],
    field: PolicyField,
) -> anyhow::Result<Vec<&'a Item>> {
    let mut having = Vec::new();
    let mut refusals = Vec::new();
    for &item in items {
        let live = live_or_why(state, item).and_then(|live| {
            match not_allowed(type_config(state, live)?, live, field) {
                Some(why) => Err(why),
                None => Ok(live),
            }
        });
        match live {
            Ok(live) => having.push(live),
            Err(why) => refusals.push(format!("#{}: {why}", item.short())),
        }
    }
    if having.is_empty() {
        bail!("{}", refusals.join("; "));
    }
    Ok(having)
}

/// Which of `items` hold a value, `holds` says for each.
fn held(items: &[&Item], holds: impl Fn(&Item) -> bool) -> HeldBy {
    match items.iter().filter(|item| holds(item)).count() {
        0 => HeldBy::None,
        count if count == items.len() => HeldBy::All,
        _ => HeldBy::Some,
    }
}

/// The labels of the live items, each marked by which of `items` have it.
fn labels(state: &State, items: &[ItemId]) -> anyhow::Result<SetInput> {
    let having = having(state, items, PolicyField::Labels)?;
    let known: BTreeSet<&Label> = state
        .live_items()
        .flat_map(|item| item.labels().values())
        .collect();
    let members = known
        .into_iter()
        .map(|label| {
            Member::new(
                label.to_string(),
                held(&having, |item| item.labels().contains(label)),
            )
        })
        .collect();
    Ok(set_input(items, Set::Labels, members))
}

/// What the agents of `lane` offer, on the devices of their principal.
fn offered_in(state: &State, lane: Option<&LaneName>) -> BTreeSet<Requirement> {
    state
        .agents()
        .filter(|(_, agent)| lane.is_some_and(|lane| agent.lanes.contains(lane)))
        .flat_map(|(id, agent)| {
            let hardware = state
                .devices()
                .filter(|device| device.principal == id.principal)
                .filter_map(|device| device.profile)
                .flat_map(|profile| profile.hardware_requirements());
            agent.capabilities.iter().cloned().chain(hardware)
        })
        .collect()
}

/// The capabilities of the agents and the requirements of the live items, each marked by which
/// of `items` require it; with what the agents of the lane of every one of them offer.
fn requirements(state: &State, items: &[ItemId]) -> anyhow::Result<SetInput> {
    let having = having(state, items, PolicyField::Requires)?;
    let offered = having
        .iter()
        .map(|item| offered_in(state, item.effective_lane(policy(state))))
        .reduce(|all, each| all.intersection(&each).cloned().collect())
        .unwrap_or_default();
    let known: BTreeSet<&Requirement> = state
        .agents()
        .flat_map(|(_, agent)| agent.capabilities.iter())
        .chain(state.live_items().flat_map(|item| item.requires().values()))
        .collect();
    let members = known
        .into_iter()
        .map(|requirement| {
            Member::new(
                requirement.to_string(),
                held(&having, |item| item.requires().contains(requirement)),
            )
        })
        .collect();
    Ok(set_input(items, Set::Requires { offered }, members))
}

fn set_input(items: &[ItemId], set: Set, members: Vec<Member>) -> SetInput {
    SetInput {
        items: items.to_vec(),
        set,
        members,
        search: Input::default(),
        index: 0,
    }
}

/// Starts a session of `agent` on `item`.
fn start_agent(
    workspace: &mut Workspace,
    item: ItemId,
    agent: AgentName,
) -> anyhow::Result<String> {
    let pushed = push_target(workspace);
    let session = workspace.start_session(agent.clone(), item, None)?;
    Ok(format!(
        "started {agent} on #{} ({}){pushed}",
        item.short(),
        session.short()
    ))
}

/// Pushes the principal's commits on the target to wf's repository before an agent may start
/// from it, and says so after what the action did: `; main: pushed 2 commits to wf`. The header
/// goes on warning of commits that could not be pushed.
fn push_target(workspace: &Workspace) -> String {
    match workspace.follow_target(Movable::Both) {
        Some(TargetFollowed::Moved(moved)) => format!("; {moved}"),
        Some(TargetFollowed::Apart(_)) | None => String::new(),
    }
}

fn stop_session(workspace: &mut Workspace, session: SessionId) -> anyhow::Result<String> {
    workspace.stop_session(session)?;
    Ok(format!("stopped {}", session.short()))
}

/// The event that makes `change` to `item`, by the rules its choice offers by; or why `item`
/// is skipped: it is gone or archived, its type has no such state or field, or it is there
/// already.
pub(super) fn change_event(
    state: &State,
    item: ItemId,
    change: &ItemChange,
) -> Result<EventBody, String> {
    let live = live_or_why(state, item)?;
    let config = type_config(state, live)?;
    let already = |is_there: bool, value: String| {
        if is_there {
            Err(format!("already {value}"))
        } else {
            Ok(())
        }
    };
    let of_type = "its type's".to_owned();
    let edit = match change {
        ItemChange::Move(to) => {
            if let Some(why) = unmovable(state, live, config, *to) {
                return Err(why);
            }
            return Ok(EventBody::ItemMoved(ItemMoved {
                item,
                to: *to,
                by_session: None,
                because: None,
            }));
        }
        ItemChange::Priority(priority) => {
            if let Some(why) = not_allowed(config, live, PolicyField::Priority) {
                return Err(why);
            }
            already(
                live.priority() == *priority,
                priority.map_or_else(|| "without a priority".to_owned(), |p| p.to_string()),
            )?;
            Change::Priority(*priority)
        }
        ItemChange::Lane(lane) => {
            already(
                live.effective_lane(policy(state)) == Some(lane),
                format!("in {lane}"),
            )?;
            Change::Lane(Some(lane.clone()))
        }
        ItemChange::Review(level) => {
            already(
                live.review_level() == level.as_ref(),
                level.as_ref().map_or(of_type, ToString::to_string),
            )?;
            Change::ReviewLevel(level.clone())
        }
        ItemChange::Recovery(level) => {
            already(
                live.recovery_level() == level.as_ref(),
                level.as_ref().map_or(of_type, ToString::to_string),
            )?;
            Change::RecoveryLevel(level.clone())
        }
        ItemChange::Labels(toggled) => {
            let changes = set_changes(config, live, PolicyField::Labels, live.labels(), toggled)?;
            let changes = changes.into_iter().map(Change::Labels).collect();
            return Ok(EventBody::ItemEdited(ItemEdited { item, changes }));
        }
        ItemChange::Requires(toggled) => {
            let changes = set_changes(
                config,
                live,
                PolicyField::Requires,
                live.requires(),
                toggled,
            )?;
            let changes = changes.into_iter().map(Change::Requires).collect();
            return Ok(EventBody::ItemEdited(ItemEdited { item, changes }));
        }
    };
    Ok(EventBody::ItemEdited(ItemEdited {
        item,
        changes: vec![edit],
    }))
}

/// What `toggled` changes of `set`, the `field` of `live`: the values put on that it lacks, and
/// those taken off that it has, as of the adds it has of them. Why `live` is skipped when its
/// type has no such field, or nothing changes.
fn set_changes<T: Clone + Ord>(
    config: &TypeConfig,
    live: &Item,
    field: PolicyField,
    set: &AddWinsSet<T>,
    toggled: &[Toggled<T>],
) -> Result<Vec<SetChange<T>>, String> {
    if let Some(why) = not_allowed(config, live, field) {
        return Err(why);
    }
    let changes: Vec<SetChange<T>> = toggled
        .iter()
        .filter_map(|toggled| match toggled {
            Toggled::On(value) => (!set.contains(value)).then(|| SetChange::Add(value.clone())),
            Toggled::Off(value) => set.contains(value).then(|| SetChange::Remove {
                value: value.clone(),
                observed: set.observed(value),
            }),
        })
        .collect();
    if changes.is_empty() {
        return Err(format!("its {} are so already", policy_field_name(field)));
    }
    Ok(changes)
}

/// What became of one item of a change.
pub(super) enum Fate {
    Changed,
    /// It could not take the change, for this reason.
    Skipped(String),
    /// Its event could not be written.
    Failed(anyhow::Error),
}

/// Makes `change` to each of `items` that can take it, with an event each, and says what it
/// did. Fails only when it changed nothing for an error.
fn change_items(
    workspace: &mut Workspace,
    items: &[ItemId],
    change: &ItemChange,
) -> anyhow::Result<String> {
    let events: Vec<(ItemId, Result<EventBody, String>)> = items
        .iter()
        .map(|item| (*item, change_event(workspace.state(), *item, change)))
        .collect();
    let opens = *change == ItemChange::Move(ItemState::Open);
    let pushed = if opens && events.iter().any(|(_, event)| event.is_ok()) {
        push_target(workspace)
    } else {
        String::new()
    };
    let fates: Vec<(ItemId, Fate)> = events
        .into_iter()
        .map(|(item, event)| {
            let fate = match event {
                Ok(body) => match workspace.author(body) {
                    Ok(_) => Fate::Changed,
                    Err(error) => Fate::Failed(error),
                },
                Err(why) => Fate::Skipped(why),
            };
            (item, fate)
        })
        .collect();
    Ok(format!("{}{pushed}", summary(change, fates)?))
}

/// What a change did to the items: `moved 3 to done; skipped #abc (held by a session)`, with
/// each that failed and why. An error when none changed and one failed.
pub(super) fn summary(change: &ItemChange, fates: Vec<(ItemId, Fate)>) -> anyhow::Result<String> {
    let mut changed = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    for (item, fate) in fates {
        let name = format!("#{}", item.short());
        match fate {
            Fate::Changed => changed.push(name),
            Fate::Skipped(why) => skipped.push(format!("{name} ({why})")),
            Fate::Failed(error) => failed.push((name, error)),
        }
    }
    if changed.is_empty() && skipped.is_empty() && failed.len() == 1 {
        let (_, error) = failed.remove(0);
        return Err(error);
    }
    let who = match &changed[..] {
        [] => "none".to_owned(),
        [one] => one.clone(),
        many => many.len().to_string(),
    };
    let level = |level: Option<String>| level.unwrap_or_else(|| "their type's".to_owned());
    let mut parts = vec![match change {
        ItemChange::Move(to) => format!("moved {who} to {to}"),
        ItemChange::Priority(priority) => format!(
            "set the priority of {who} to {}",
            priority.map_or_else(|| "none".to_owned(), |p| p.to_string())
        ),
        ItemChange::Lane(lane) => format!("moved {who} to the lane {lane}"),
        ItemChange::Review(review) => format!(
            "set the review of {who} to {}",
            level(review.as_ref().map(ToString::to_string))
        ),
        ItemChange::Recovery(recovery) => format!(
            "set the recovery of {who} to {}",
            level(recovery.as_ref().map(ToString::to_string))
        ),
        ItemChange::Labels(_) => format!("changed the labels of {who}"),
        ItemChange::Requires(_) => format!("changed the requirements of {who}"),
    }];
    if !skipped.is_empty() {
        parts.push(format!("skipped {}", skipped.join(", ")));
    }
    parts.extend(
        failed
            .iter()
            .map(|(name, error)| format!("{name} failed: {error:#}")),
    );
    let what = parts.join("; ");
    if changed.is_empty() && !failed.is_empty() {
        bail!(what);
    }
    Ok(what)
}

/// Writes a new item in `$EDITOR`, as `wf item add` does without a title. An empty title
/// creates nothing.
fn add_item(workspace: &mut Workspace, terminal: &mut DefaultTerminal) -> anyhow::Result<String> {
    let mut new_item = NewItemDraft {
        item_type: TypeName::task(),
        state: None,
        draft: Draft::default(),
    };
    preset_priority(workspace, &mut new_item);
    let markdown = new_item.to_markdown()?;
    let new_item = suspended(terminal, || {
        edit_until_valid(&markdown, ".md", NewItemDraft::from_markdown)
    })??;
    if new_item.draft.title.trim().is_empty() {
        return Ok("nothing created: the title is empty".to_owned());
    }
    let item = create_item(workspace, new_item)?;
    Ok(format!("created #{}", item.short()))
}

/// Edits `item` in `$EDITOR`, as `wf item edit` does.
fn edit_item(
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
    item: ItemId,
) -> anyhow::Result<String> {
    let draft = {
        let ItemEntry::Live(live) = workspace
            .state()
            .item(item)
            .ok_or_else(|| anyhow!("#{} is gone", item.short()))?
        else {
            bail!("#{} is archived; unarchive it to edit", item.short());
        };
        Draft::of(live)
    };
    let markdown = draft.to_markdown()?;
    let draft = suspended(terminal, || {
        edit_until_valid(&markdown, ".md", Draft::from_markdown)
    })??;
    let changes = match workspace.state().item(item) {
        Some(ItemEntry::Live(live)) => draft.changes(live),
        Some(ItemEntry::Archived(_)) | None => bail!("#{} is gone", item.short()),
    };
    if changes.is_empty() {
        return Ok("nothing changed".to_owned());
    }
    workspace.author(EventBody::ItemEdited(ItemEdited { item, changes }))?;
    Ok(format!("edited #{}", item.short()))
}

fn permit(
    workspace: &mut Workspace,
    request: Request,
    answer: Permission,
) -> anyhow::Result<String> {
    let held = workspace.answer_permission(request.session, request.since_ms, answer)?;
    let verb = match answer {
        Permission::Allow => "allowed",
        Permission::Deny => "denied",
    };
    Ok(format!("{verb}: {}", held.what))
}

/// Writes a comment on `item` in `$EDITOR`, starting from `text`, then posts it.
fn comment_in_editor(
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
    item: ItemId,
    text: String,
) -> anyhow::Result<String> {
    let title = workspace
        .state()
        .item(item)
        .map(|view| format!(" \"{}\"", view.title()))
        .unwrap_or_default();
    let template = format!(
        "{text}\n{SCISSORS}\nYour comment on #{}{title}\n",
        item.short()
    );
    let text = suspended(terminal, || edit_in_editor(&template, ".md"))??;
    let text = above_scissors(&text);
    if text.is_empty() {
        return Ok("nothing written, no comment posted".to_owned());
    }
    comment(workspace, item, text)
}

/// Writes the comment that resolves a blocker in `$EDITOR`, starting from `text`.
fn resolve_in_editor(
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
    item: ItemId,
    blocker: CommentId,
    text: String,
) -> anyhow::Result<String> {
    let question = blocker_text(workspace, blocker);
    let template = format!(
        "{text}\n{SCISSORS}\nYour answer to the blocker {} on #{}:\n\n{question}\n",
        blocker.short(),
        item.short()
    );
    let text = suspended(terminal, || edit_in_editor(&template, ".md"))??;
    let text = above_scissors(&text);
    if text.is_empty() {
        return Ok("nothing written, the blocker stays open".to_owned());
    }
    resolve(workspace, item, blocker, text)
}

fn page_diff(
    workspace: &Workspace,
    terminal: &mut DefaultTerminal,
    item: ItemId,
) -> anyhow::Result<String> {
    let git = workspace.repository()?;
    let work = item_work(workspace, &git, item)?;
    // The pager stays open on a short diff too, so quitting it goes back to the dashboard.
    suspended(terminal, || {
        git.show_diff(&work, &[], wf_vcs::Pager::StaysOpen)
    })??;
    Ok(String::new())
}

/// Requests changes on the work of `item`, with the comments on lines drafted for its review.
/// Without a change request among them, the change requests are written in `$EDITOR` first, one
/// per line.
fn request_changes(
    workspace: &mut Workspace,
    terminal: &mut DefaultTerminal,
    item: ItemId,
    reviewed: Option<CommitId>,
    comments: &[LineComment],
) -> anyhow::Result<Outcome> {
    let commit = submitted(workspace.state(), item, reviewed)?;
    let on_lines = comments
        .iter()
        .filter(|comment| comment.kind == CommentKind::ChangeRequest)
        .count();
    let mut changes = Vec::new();
    if on_lines == 0 {
        let template = format!(
            "\n{SCISSORS}\nThe changes the work of #{} needs, one per line.\n",
            item.short()
        );
        let text = suspended(terminal, || edit_in_editor(&template, ".md"))??;
        changes = above_scissors(&text)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();
        if changes.is_empty() {
            return Ok(Outcome::Did(
                "no changes written, the review still waits".to_owned(),
            ));
        }
    }
    let mut sink = WorkspaceSink {
        workspace,
        item,
        commit,
        overruled: 0,
    };
    let sent = send_review(&mut sink, comments, &changes, Verdict::RequestChanges);
    let count = changes.len() + on_lines;
    let plain = comments.len() - on_lines;
    reviewed_or_failed(sent, item, || {
        let also = if plain > 0 {
            format!(" and {plain} comment{}", plural(plain))
        } else {
            String::new()
        };
        format!(
            "requested {count} change{} on #{}{also}",
            plural(count),
            item.short()
        )
    })
}

/// A review that failed after `drafts` of its comments on lines and `changes` of its written
/// change requests were posted.
struct Unsent {
    drafts: usize,
    changes: usize,
    error: anyhow::Error,
}

fn reviewed_or_failed(
    sent: Result<(), Unsent>,
    item: ItemId,
    what: impl FnOnce() -> String,
) -> anyhow::Result<Outcome> {
    match sent {
        Ok(()) => Ok(Outcome::Reviewed { item, what: what() }),
        Err(Unsent {
            drafts: 0,
            changes: 0,
            error,
        }) => Err(error),
        Err(Unsent {
            drafts,
            changes,
            error,
        }) => Ok(Outcome::ReviewFailed {
            item,
            posted: drafts,
            error: if changes == 0 {
                error
            } else {
                error.context(format!(
                    "{changes} written change request{} stay posted",
                    plural(changes)
                ))
            },
        }),
    }
}

/// Where a review is sent to.
trait ReviewSink {
    fn line_comment(&mut self, comment: &LineComment) -> anyhow::Result<()>;
    fn change_request(&mut self, text: &str) -> anyhow::Result<()>;
    fn verdict(&mut self, verdict: Verdict) -> anyhow::Result<()>;
}

struct WorkspaceSink<'a> {
    workspace: &'a mut Workspace,
    item: ItemId,
    commit: Option<CommitId>,
    /// How many change requests the verdict overruled and resolved.
    overruled: usize,
}

impl ReviewSink for WorkspaceSink<'_> {
    fn line_comment(&mut self, comment: &LineComment) -> anyhow::Result<()> {
        post_line_comment(self.workspace, self.item, comment.clone())?;
        Ok(())
    }

    fn change_request(&mut self, text: &str) -> anyhow::Result<()> {
        self.workspace.author(EventBody::Commented(Commented {
            kind: CommentKind::ChangeRequest,
            ..Commented::plain(self.item, text)
        }))?;
        Ok(())
    }

    fn verdict(&mut self, verdict: Verdict) -> anyhow::Result<()> {
        let written = write_verdict(self.workspace, self.item, self.commit, verdict, None)?;
        self.overruled = written.overruled;
        Ok(())
    }
}

/// Posts the drafted comments on lines and the `changes` as change requests, then gives the
/// verdict.
fn send_review(
    sink: &mut impl ReviewSink,
    comments: &[LineComment],
    changes: &[String],
    verdict: Verdict,
) -> Result<(), Unsent> {
    let mut sent = Unsent {
        drafts: 0,
        changes: 0,
        error: anyhow::anyhow!("sent"),
    };
    let mut send = || -> anyhow::Result<()> {
        for comment in comments {
            sink.line_comment(comment)?;
            sent.drafts += 1;
        }
        for change in changes {
            sink.change_request(change)?;
            sent.changes += 1;
        }
        sink.verdict(verdict)
    };
    send().map_err(|error| Unsent { error, ..sent })
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// ` with 2 comments on lines`, or nothing for none.
fn with(comments: &[LineComment]) -> String {
    match comments.len() {
        0 => String::new(),
        count => format!(" with {count} comment{} on lines", plural(count)),
    }
}

fn post_line_comment(
    workspace: &mut Workspace,
    item: ItemId,
    comment: LineComment,
) -> anyhow::Result<String> {
    let location = comment.lines.location();
    let kind = comment.kind;
    workspace.author(EventBody::Commented(Commented {
        kind,
        lines: Some(comment.lines),
        ..Commented::plain(item, comment.text)
    }))?;
    Ok(format!(
        "wrote a {} on {location} of #{}",
        kind.label(),
        item.short()
    ))
}

fn comment(workspace: &mut Workspace, item: ItemId, text: String) -> anyhow::Result<String> {
    workspace.author(EventBody::Commented(Commented::plain(item, text)))?;
    Ok(format!("commented on #{}", item.short()))
}

fn mark_mentions_read(
    workspace: &mut Workspace,
    item: ItemId,
    up_to: CommentId,
) -> anyhow::Result<String> {
    workspace.author(EventBody::MentionsRead(MentionsRead { item, up_to }))?;
    Ok(format!("marked the mentions on #{} read", item.short()))
}

fn resolve(
    workspace: &mut Workspace,
    item: ItemId,
    blocker: CommentId,
    text: String,
) -> anyhow::Result<String> {
    workspace.author(EventBody::Commented(Commented {
        resolves: vec![blocker],
        ..Commented::plain(item, text)
    }))?;
    Ok(format!("resolved {}", blocker.short()))
}

/// The commit the work of `item` was submitted as, if it is what the principal `reviewed`.
fn submitted(
    state: &State,
    item: ItemId,
    reviewed: Option<CommitId>,
) -> anyhow::Result<Option<CommitId>> {
    let (commit, _) = state
        .submission(item)
        .ok_or_else(|| anyhow!("#{} has no submitted work to review", item.short()))?;
    if commit != reviewed {
        bail!(
            "#{} was submitted again or its branch moved since you looked; look at the diff again",
            item.short()
        );
    }
    Ok(commit)
}

/// The text of a blocker, quoted, for reading it while answering.
fn blocker_text(workspace: &Workspace, blocker: CommentId) -> String {
    let text = match workspace.event(&blocker.into()) {
        Ok(Some(event)) => {
            // A blocker is a comment; anything else has no text to quote.
            if let EventBody::Commented(comment) = event.content.body {
                comment.text
            } else {
                String::new()
            }
        }
        Ok(None) | Err(_) => String::new(),
    };
    text.lines()
        .map(|line| format!("> {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn above_scissors(text: &str) -> String {
    text.split(SCISSORS)
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Runs `run` on the plain terminal, as the dashboard left it, and draws the dashboard again
/// afterwards.
fn suspended<T>(terminal: &mut DefaultTerminal, run: impl FnOnce() -> T) -> anyhow::Result<T> {
    super::stop_reports()?;
    ratatui::restore();
    let result = run();
    enable_raw_mode()?;
    execute!(std::io::stdout(), EnterAlternateScreen)?;
    super::start_reports()?;
    terminal.clear()?;
    Ok(result)
}

/// Opens `url` in the browser, with what the system opens URLs with. The browser is the
/// principal's and goes on after the dashboard, so it is not waited for.
fn open_in_browser(url: &str) -> anyhow::Result<String> {
    open::that_detached(url).map_err(|error| anyhow!("could not open {url}: {error}"))?;
    Ok(format!("opened {url}"))
}

#[cfg(test)]
mod tests {
    use wf_core::session::EndReason;
    use wf_core::testing::*;

    use super::*;

    #[test]
    fn only_what_is_above_the_scissors_counts() {
        let text = format!("Use humantime.\n\n{SCISSORS}\n> Which crate?\n");
        assert_eq!(above_scissors(&text), "Use humantime.");
        assert_eq!(above_scissors(&format!("\n{SCISSORS}\n> Which?")), "");
    }

    #[test]
    fn a_verdict_is_only_for_the_submission_that_was_looked_at() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let apply = |state: &mut State, body| fixture.apply(state, 0, 1_000, body);
        apply(&mut state, define_agent("coder"));
        let item = apply(&mut state, create("task", "Work")).id().into();
        assert!(submitted(&state, item, None).is_err(), "nothing submitted");

        let session = apply(&mut state, start_session("coder", item)).id().into();
        let submitted_commit =
            CommitId::Git("a8d4948400000000000000000000000000000000".parse().unwrap());
        apply(&mut state, submit_session(session, submitted_commit));
        assert_eq!(
            submitted(&state, item, Some(submitted_commit)).unwrap(),
            Some(submitted_commit)
        );
        let moved_on = CommitId::Git("b8d4948400000000000000000000000000000000".parse().unwrap());
        let refused = submitted(&state, item, Some(moved_on)).unwrap_err();
        assert!(
            refused.to_string().contains("look at the diff again"),
            "{refused}"
        );
        assert!(submitted(&state, item, None).is_err());
    }

    #[test]
    fn an_item_a_work_session_holds_is_not_offered_to_open() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let apply = |state: &mut State, body| fixture.apply(state, 0, 1_000, body);
        apply(&mut state, define_agent("coder"));
        let item = apply(&mut state, create("task", "Work")).id().into();
        let session = apply(&mut state, start_session("coder", item)).id().into();
        apply(&mut state, moved(item, ItemState::Active));
        let offered = |state: &State| {
            let Choice::State { states, .. } = states(state, &[item]).unwrap() else {
                panic!("not a choice of states");
            };
            states
        };
        assert_eq!(
            offered(&state),
            [ItemState::Draft, ItemState::Done, ItemState::Cancelled]
        );

        apply(&mut state, end_session(session, EndReason::Released));
        assert!(offered(&state).contains(&ItemState::Open));
    }

    /// Fails the `fail_at`th call to it, counting from 0.
    struct FakeSink {
        calls: usize,
        fail_at: usize,
    }

    impl FakeSink {
        fn call(&mut self) -> anyhow::Result<()> {
            self.calls += 1;
            if self.calls - 1 == self.fail_at {
                bail!("write failed");
            }
            Ok(())
        }
    }

    impl ReviewSink for FakeSink {
        fn line_comment(&mut self, _: &LineComment) -> anyhow::Result<()> {
            self.call()
        }
        fn change_request(&mut self, _: &str) -> anyhow::Result<()> {
            self.call()
        }
        fn verdict(&mut self, _: Verdict) -> anyhow::Result<()> {
            self.call()
        }
    }

    fn line_comment() -> LineComment {
        LineComment {
            kind: CommentKind::Plain,
            lines: wf_core::event::LineAnchor {
                commit: CommitId::Git("b8d4948400000000000000000000000000000000".parse().unwrap()),
                path: "src/lib.rs".to_owned(),
                side: wf_core::event::DiffSide::New,
                first: 1,
                last: 1,
                quote: String::new(),
            },
            text: "Say why.".to_owned(),
        }
    }

    fn an_item() -> ItemId {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture
            .apply(&mut state, 0, 1_000, create("task", "Work"))
            .id()
            .into()
    }

    fn failed_review(fail_at: usize) -> Result<(), Unsent> {
        let mut sink = FakeSink { calls: 0, fail_at };
        let comments = [line_comment(), line_comment()];
        let changes = ["Rename it.".to_owned()];
        send_review(&mut sink, &comments, &changes, Verdict::RequestChanges)
    }

    #[test]
    fn a_review_that_fails_before_anything_is_posted_is_an_error() {
        let item = an_item();
        let outcome = reviewed_or_failed(failed_review(0), item, String::new);
        assert!(outcome.is_err());
    }

    #[test]
    fn a_review_that_fails_after_drafts_were_posted_says_how_many() {
        let item = an_item();
        let Ok(Outcome::ReviewFailed { posted, .. }) =
            reviewed_or_failed(failed_review(1), item, String::new)
        else {
            panic!("expected ReviewFailed");
        };
        assert_eq!(posted, 1);
    }

    #[test]
    fn a_review_that_fails_at_the_verdict_leaves_the_posted_change_requests_named() {
        let item = an_item();
        let Ok(Outcome::ReviewFailed { posted, error, .. }) =
            reviewed_or_failed(failed_review(3), item, String::new)
        else {
            panic!("expected ReviewFailed");
        };
        assert_eq!(posted, 2);
        assert!(format!("{error:#}").contains("1 written change request stay posted"));
    }

    #[test]
    fn a_review_that_goes_through_is_reviewed() {
        let item = an_item();
        let sent = failed_review(usize::MAX);
        let outcome = reviewed_or_failed(sent, item, || "approved".to_owned()).unwrap();
        assert!(matches!(outcome, Outcome::Reviewed { .. }));
    }

    #[test]
    fn a_change_that_failed_for_every_item_is_an_error_and_one_that_changed_some_names_those_that_failed()
     {
        let [first, second] = [ItemId::from_bytes([1; 32]), ItemId::from_bytes([2; 32])];
        let change = ItemChange::Move(ItemState::Done);
        let failed = || Fate::Failed(anyhow!("write failed"));
        let alone = summary(&change, vec![(first, failed())]).unwrap_err();
        assert_eq!(alone.to_string(), "write failed");
        let all = summary(&change, vec![(first, failed()), (second, failed())]).unwrap_err();
        assert!(all.to_string().contains("failed: write failed"), "{all}");
        let some = summary(&change, vec![(first, Fate::Changed), (second, failed())]).unwrap();
        assert_eq!(
            some,
            format!(
                "moved #{} to done; #{} failed: write failed",
                first.short(),
                second.short()
            )
        );
        let skipped = summary(
            &change,
            vec![(first, Fate::Skipped("already done".to_owned()))],
        );
        assert_eq!(
            skipped.unwrap(),
            format!(
                "moved none to done; skipped #{} (already done)",
                first.short()
            )
        );
    }
}
