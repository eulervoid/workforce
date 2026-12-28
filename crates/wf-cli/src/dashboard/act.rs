//! Carrying out what the keys of the dashboard ask of the workforce: the same events the commands
//! write, without their output, which would draw over the dashboard.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::num::NonZeroU32;

use anyhow::{Context, anyhow, bail};
use crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::execute;
use tui_input::Input;
use wf_core::autonomy::{PermissionMode, StartMode};
use wf_core::crdt::{AddWinsSet, SetChange};
use wf_core::event::{
    BundleChange, BundleEdited, BundleMoved, Change, CommentKind, Commented, DeviceProfile,
    EventBody, ItemRef, TaskEdited, TaskMoved,
};
use wf_core::id::{BundleId, CommentId, HashId, ItemId, SessionId, TaskId};
use wf_core::identity::{AgentId, DeviceKey, PrincipalKey};
use wf_core::inbox::Unread;
use wf_core::item::{Bundle, BundleState, Priority, Task, TaskEntry, TaskState};
use wf_core::lifecycle::AfterStop;
use wf_core::name::{AgentName, HarnessName, Label, Requirement};
use wf_core::policy::Policy;
use wf_core::remedy::Remedy;
use wf_core::session::{AgentRole, AgentRoles, CommitId, SessionRole, Verdict};
use wf_core::state::{AgentDefinition, State};
use wf_core::validate::PolicyViolation;
use wf_harness::{KnownHarness, Permission};

use super::app::{
    AgentEdit, AgentField, BundleField, Choice, Effect, Field, HeldBy, Kept, Member, ModelInput,
    OWN_CHOICE, Prompt, Request, Set, SetInput, Starter, TaskChange, Toggled, Unsent, Written,
};
use super::diff::LineComment;
use super::terminal::Terminal;
use crate::agent_draft::{AgentDraft, NewAgentDraft};
use crate::commands::{
    Defined, NOTHING_CREATED, change_agent, create_agent, create_task, draft_changes,
    edit_in_editor, edit_until_valid, free_name, new_agent_parser, preset_priority, resolving,
    save_agent_edits, task_work, write_verdict,
};
use crate::devices::set_sessions_here;
use crate::draft::{BundleDraft, Draft, NewTaskDraft};
use crate::report::{Report, advised};
use crate::view::{BundleRefView, TargetFollowed, bundle_ref_view};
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
    Changed { items: Vec<TaskId>, what: String },
    /// What was written for `unsent` could not be sent, or not all of it, for `error`; `text` is
    /// what is left to send.
    NotSent {
        unsent: Unsent,
        kept: Kept,
        error: anyhow::Error,
    },
    /// Something to pick or answer before it can be done.
    Ask(Prompt),
    /// A comment on lines written in `$EDITOR`, a draft of the review of `item` in place of the
    /// draft `replacing`.
    Drafted {
        item: TaskId,
        comment: LineComment,
        replacing: Option<usize>,
    },
    /// The first `posted` drafts of the review of `item` were posted, then it failed with `error`;
    /// `changes` are the changes written for it that were not posted, one per line.
    ReviewFailed {
        item: TaskId,
        posted: usize,
        changes: String,
        error: anyhow::Error,
    },
    /// The review of `item` was sent with the comments on lines drafted for it, as `what` says.
    Reviewed { item: TaskId, what: String },
}

impl Outcome {
    /// What sending `kept`, written for `unsent`, came to.
    fn sent(sent: anyhow::Result<String>, unsent: Unsent, kept: impl Into<Kept>) -> Self {
        match sent {
            Ok(what) => Outcome::Did(what),
            Err(error) => Outcome::NotSent {
                unsent,
                kept: kept.into(),
                error,
            },
        }
    }
}

/// Carries out `effect`. `kept` is the text not sent before that it was written for
/// ([`Effect::written_in_editor`]), which `$EDITOR` starts from.
pub fn carry_out(
    effect: Effect,
    kept: Option<Kept>,
    workspace: &mut Workspace,
    terminal: &mut Terminal,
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
        Effect::ChooseStart { item } => Ok(Outcome::Ask(Prompt::Choose(starters(
            workspace.state(),
            workspace.device_key(),
            workspace.principal(),
            item,
        )?))),
        Effect::ChooseField { items } => Ok(Outcome::Ask(Prompt::Choose(fields(
            workspace.state(),
            &items,
        )?))),
        Effect::ChooseWorkAt { item } => {
            let events = workspace.item_events(&[item.into()])?;
            Ok(Outcome::Ask(Prompt::Choose(comments_with_work(
                workspace.state(),
                &events,
                item,
            )?)))
        }
        Effect::AddTask { bundle } => add_task(workspace, terminal, bundle, kept),
        Effect::ChooseBundleField { bundle } => Ok(Outcome::Ask(Prompt::Choose(bundle_fields(
            workspace.state(),
            bundle,
        )?))),
        Effect::EditBundle { bundle, field } => {
            edit_bundle(workspace, terminal, bundle, field, kept)
        }
        Effect::MoveBundle { bundle, to } => {
            let event =
                move_bundle_event(workspace.state(), bundle, to).map_err(|why| anyhow!(why))?;
            workspace.author(event)?;
            Ok(Outcome::Did(format!("moved #{} to {to}", bundle.short())))
        }
        Effect::ArchiveBundle { bundle } => {
            let event =
                archive_bundle_event(workspace.state(), bundle).map_err(|why| anyhow!(why))?;
            workspace.author(event)?;
            Ok(Outcome::Did(format!(
                "archived #{}; `wf bundle unarchive` undoes it",
                bundle.short()
            )))
        }
        Effect::SetBundlePriority { bundle, priority } => {
            let event = bundle_priority_event(workspace.state(), bundle, priority)
                .map_err(|why| anyhow!(why))?;
            workspace.author(event)?;
            Ok(Outcome::Did(format!(
                "set the priority of #{} to {}",
                bundle.short(),
                priority.map_or_else(|| "none".to_owned(), |p| p.to_string())
            )))
        }
        Effect::AddAgent => add_agent(workspace, terminal, kept),
        Effect::EditAgent { agent } => edit_agent(workspace, terminal, agent, kept),
        Effect::ChooseAgentField { agent } => Ok(Outcome::Ask(Prompt::Choose(agent_fields(
            workspace.state(),
            workspace.device_key(),
            workspace.principal(),
            &agent,
        )?))),
        Effect::EditAgentField { agent, field } => {
            let device = workspace.device_key();
            match agent_asked(
                workspace.state(),
                device,
                workspace.principal(),
                &agent,
                field,
            )? {
                Some(prompt) => Ok(Outcome::Ask(prompt)),
                None => edit_agent(workspace, terminal, agent, kept),
            }
        }
        Effect::ChangeAgent { agent, edit } => {
            // Refused as in the menu, which it may have been opened from before.
            own_agent(workspace.state(), workspace.principal(), &agent)?;
            let changed = change_agent(workspace, &agent.name, |current| {
                agent_edited(&agent.name, current, &edit)
            })?;
            Ok(Outcome::Did(match changed {
                Some(defined) => defined.said?,
                None => "nothing changed".to_owned(),
            }))
        }
        Effect::SetSessionsHere { agent, sessions } => {
            own_agent(workspace.state(), workspace.principal(), &agent)?;
            let written = set_sessions_here(workspace, &agent.name, sessions)?;
            Ok(Outcome::Did(match (written, sessions) {
                (None, _) => "nothing changed".to_owned(),
                (Some(_), None) => format!("this device no longer runs {}", agent.name),
                (Some(profile), Some(sessions)) => {
                    let limit = profile.max_sessions;
                    let limited = if limit < sessions.get() {
                        format!(", but {limit} in all; `wf device edit --max-sessions` raises that")
                    } else {
                        String::new()
                    };
                    format!(
                        "this device runs up to {sessions} of {} at once{limited}",
                        agent.name
                    )
                }
            }))
        }
        Effect::Edit { items, field } => edit(workspace, terminal, &items, field, kept),
        Effect::Change { items, change } => {
            let what = change_tasks(workspace, &items, &change)?;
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
            Ok(reviewed_or_failed(sent, item, &[], || {
                format!(
                    "approved #{}{}{}",
                    item.short(),
                    with(&comments),
                    resolving(sink.overruled)
                )
            }))
        }
        Effect::RequestChanges {
            item,
            reviewed,
            comments,
        } => request_changes(workspace, terminal, item, reviewed, &comments, kept),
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
            if comment.text.is_empty() {
                comment.text = kept.map(|kept| kept.text).unwrap_or_default();
            }
            let below = format!(
                "Your {} on {} of #{}:\n\n{quote}",
                comment.kind.label(),
                comment.lines.location(),
                item.short()
            );
            let unsent = Unsent::LineComment {
                item,
                lines: comment.lines.clone(),
            };
            let written = write_above(terminal, &comment.text, &below);
            match (written, then) {
                (Ok(text), _) => comment.text = text,
                // The draft being edited takes what was typed so far.
                (Err(_), Written::Draft { replacing: Some(_) }) if !comment.text.is_empty() => {}
                (Err(error), _) => {
                    return Ok(Outcome::NotSent {
                        unsent,
                        kept: comment.text.into(),
                        error,
                    });
                }
            }
            if comment.text.is_empty() {
                return Ok(Outcome::Did("nothing written".to_owned()));
            }
            match then {
                Written::Post => {
                    let text = comment.text.clone();
                    let sent = post_line_comment(workspace, item, comment);
                    Ok(Outcome::sent(sent, unsent, text))
                }
                Written::Draft { replacing } => Ok(Outcome::Drafted {
                    item,
                    comment,
                    replacing,
                }),
            }
        }
        Effect::PostLineComment { item, comment } => {
            let unsent = Unsent::LineComment {
                item,
                lines: comment.lines.clone(),
            };
            let text = comment.text.clone();
            let sent = post_line_comment(workspace, item, comment);
            Ok(Outcome::sent(sent, unsent, text))
        }
        Effect::StartSession { item, agent } => {
            start_agent(workspace, item, agent).map(Outcome::Did)
        }
        Effect::StopSession { session, note } => {
            let text = note.clone().unwrap_or_default();
            let stopped = stop_session(workspace, session, note);
            Ok(Outcome::sent(stopped, Unsent::StopNote { session }, text))
        }
        Effect::Comment { item, text } => Ok(comment(workspace, item, text)),
        Effect::CommentInEditor { item, text } => {
            let text = if text.is_empty() {
                kept.map(|kept| kept.text).unwrap_or_default()
            } else {
                text
            };
            Ok(comment_in_editor(workspace, terminal, item, text))
        }
        Effect::Permit { request, answer } => permit(workspace, request, answer).map(Outcome::Did),
        Effect::MarkRead { item, unread } => mark_read(workspace, item, unread).map(Outcome::Did),
        Effect::Resolve {
            item,
            blocker,
            text,
        } => Ok(resolve(workspace, item, blocker, text)),
        Effect::ResolveInEditor {
            item,
            blocker,
            text,
        } => {
            let text = if text.is_empty() {
                kept.map(|kept| kept.text).unwrap_or_default()
            } else {
                text
            };
            Ok(resolve_in_editor(workspace, terminal, item, blocker, text))
        }
        Effect::PageDiff { item } => page_diff(workspace, terminal, item).map(Outcome::Did),
        Effect::RetryMerge { item } => {
            workspace.retry_merge(item)?;
            Ok(Outcome::Did(format!(
                "trying to merge #{} now",
                item.short()
            )))
        }
        Effect::OpenPullRequest { url } => open_in_browser(&url).map(Outcome::Did),
    }
}

/// The agents of the principal of this machine, the policy's default agent first. A draft can be
/// released for the dispatcher too, which comes first. A blocked item is refused right away, or
/// for a draft only released ([`State::ensure_unblocked`]). An item that a live session holds is
/// refused right away, before a starter is picked for nothing, unless the daemon could take it
/// over: whether its device is gone, the daemon answers.
pub(super) fn starters(
    state: &State,
    device: DeviceKey,
    principal: PrincipalKey,
    item: TaskId,
) -> anyhow::Result<Choice> {
    state.ensure_takeable(item, &SessionRole::Work, device)?;
    let draft = matches!(
        state.task(item),
        Some(TaskEntry::Live(live)) if live.state() == TaskState::Draft
    );
    // A blocked draft can still be released: the dispatcher starts it once it is free.
    let blocked = state.ensure_unblocked(item);
    if !draft {
        blocked.clone()?;
    }
    let default = state
        .policy()
        .and_then(|stored| stored.policy.default_agent.clone());
    let mut agents: Vec<AgentName> = state
        .agents()
        .filter(|(id, _)| id.principal == principal)
        .map(|(id, _)| id.name.clone())
        .collect();
    agents.sort_by_key(|agent| Some(agent) != default.as_ref());
    if blocked.is_err() {
        agents.clear();
    }
    if agents.is_empty() && !draft {
        return Err(advised(
            "you have no agents",
            Remedy::run("add one", "wf agent add"),
        ));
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

/// The states a principal moves an item to, in the order they are offered. `active` is the
/// runner's, and `review` only takes back submitted work ([`State::ensure_reviewable`]).
const MOVABLE: [TaskState; 5] = [
    TaskState::Draft,
    TaskState::Open,
    TaskState::Review,
    TaskState::Done,
    TaskState::Cancelled,
];

/// Why the principal cannot move `live` to `to`, if they cannot: it is there already, the state
/// is `open` while a work session holds it, which waits until none does, or it is `review`
/// without a submission that still stands.
fn unmovable(state: &State, live: &Task, to: TaskState) -> Option<String> {
    if to == live.state() {
        return Some(format!("already {to}"));
    }
    if !MOVABLE.contains(&to) {
        return Some(format!("only its sessions move it to {to}"));
    }
    if to == TaskState::Open && state.holder(live.id(), &SessionRole::Work).is_some() {
        return Some(match live.state() {
            TaskState::Active => "already active".to_owned(),
            TaskState::Draft
            | TaskState::Open
            | TaskState::Review
            | TaskState::Done
            | TaskState::Cancelled => "held by a session".to_owned(),
        });
    }
    if to == TaskState::Review {
        return state
            .ensure_reviewable(live.id())
            .err()
            .map(|why| why.to_string());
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
    items: &[TaskId],
    offer: impl Fn(TaskId) -> Result<Offer<T>, String>,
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
fn state_offer(state: &State, item: TaskId) -> Result<Offer<TaskState>, String> {
    let live = live_or_why(state, item)?;
    let options: Vec<TaskState> = MOVABLE
        .into_iter()
        .filter(|to| unmovable(state, live, *to).is_none())
        .collect();
    if options.is_empty() {
        return Err(format!("a task that is {} cannot be moved", live.state()));
    }
    Ok(Offer {
        options,
        current: None,
    })
}

/// The states the principal can move any of `items` to, less where each is.
fn states(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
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
    item: TaskId,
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
        .item()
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
fn live(state: &State, item: TaskId) -> anyhow::Result<&Task> {
    live_or_why(state, item).map_err(|why| anyhow!("#{} is {why}", item.short()))
}

/// The item `item`, while it is live; else whether it is gone or archived.
fn live_or_why(state: &State, item: TaskId) -> Result<&Task, String> {
    match state.task(item).ok_or("gone")? {
        TaskEntry::Live(live) => Ok(live),
        TaskEntry::Archived(_) => Err("archived".to_owned()),
    }
}

fn policy(state: &State) -> &Policy {
    &state.policy().expect("a workforce has a policy").policy
}

/// The edit menu of `items`: each field with what it is now, or `differs` where they differ. The
/// title and body are edited one item at a time.
pub(super) fn fields(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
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
fn field_values(state: &State, item: TaskId, fields: &[Field]) -> Result<Vec<String>, String> {
    let live = live_or_why(state, item)?;
    let tasks = &policy(state).tasks;
    let of_policy = |level: &dyn std::fmt::Display| format!("{level} (the policy's)");
    let listed = |values: Vec<String>| {
        if values.is_empty() {
            "—".to_owned()
        } else {
            values.join(", ")
        }
    };
    let value = |field: Field| match field {
        Field::Text => "in $EDITOR".to_owned(),
        Field::State => live.state().to_string(),
        Field::Priority => live
            .priority()
            .map_or_else(|| "—".to_owned(), |priority| priority.to_string()),
        Field::Review => live
            .review_level()
            .map_or_else(|| of_policy(&tasks.review), ToString::to_string),
        Field::Recovery => live
            .recovery_level()
            .map_or_else(|| of_policy(&tasks.recovery), ToString::to_string),
        Field::Labels => listed(live.labels().values().map(ToString::to_string).collect()),
        Field::Requires => listed(live.requires().values().map(ToString::to_string).collect()),
        Field::Bundle => state.bundle_of(live).map_or_else(
            || "—".to_owned(),
            |bundle| format!("#{} {}", bundle.id().short(), bundle.title()),
        ),
    };
    Ok(fields.iter().map(|field| value(*field)).collect())
}

/// Asks for the new value of `field` of `items`, or for the title and body of one, edits them
/// in `$EDITOR`.
fn edit(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    items: &[TaskId],
    field: Field,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    match asked(workspace.state(), items, field)? {
        Some(prompt) => Ok(Outcome::Ask(prompt)),
        None => match items {
            [item] => edit_task(workspace, terminal, *item, kept),
            _ => bail!("the title and body are edited one task at a time"),
        },
    }
}

/// What asks for the new value of `field` of `items`: a choice, or the set input. `None` for
/// the title and body, which are written in `$EDITOR`.
pub(super) fn asked(
    state: &State,
    items: &[TaskId],
    field: Field,
) -> anyhow::Result<Option<Prompt>> {
    Ok(Some(match field {
        Field::Text => return Ok(None),
        Field::State => Prompt::Choose(states(state, items)?),
        Field::Priority => Prompt::Choose(priorities(state, items)?),
        Field::Review => Prompt::Choose(review_levels(state, items)?),
        Field::Recovery => Prompt::Choose(recovery_levels(state, items)?),
        Field::Labels => Prompt::Set(labels(state, items)?),
        Field::Requires => Prompt::Set(requirements(state, items)?),
        Field::Bundle => Prompt::Choose(bundles(state, items)?),
    }))
}

/// The live bundles, most urgent first, and none, starting on the items' when they share one.
fn bundles(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
    let listed: Vec<Option<BundleRefView>> = crate::view::bundle_list(state, false)
        .iter()
        .filter_map(|summary| state.bundle(summary.id))
        .map(|bundle| Some(bundle_ref_view(bundle)))
        .chain([None])
        .collect();
    let (bundles, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
        Ok(Offer {
            options: listed.clone(),
            current: Some(state.bundle_of(live).map(bundle_ref_view)),
        })
    })?;
    Ok(Choice::Bundle {
        items: items.to_vec(),
        bundles,
        index,
    })
}

/// The bundles move between these states, in this order.
const BUNDLE_STATES: [BundleState; 4] = [
    BundleState::Draft,
    BundleState::Open,
    BundleState::Done,
    BundleState::Cancelled,
];

/// `bundle`, unless it is gone or archived.
fn live_bundle(state: &State, bundle: BundleId) -> Result<&Bundle, String> {
    let found = state
        .bundle(bundle)
        .ok_or_else(|| format!("#{} is gone", bundle.short()))?;
    if found.item().archived_at().is_some() {
        return Err(format!(
            "#{} is archived; unarchive it first",
            bundle.short()
        ));
    }
    Ok(found)
}

/// The edit menu of `bundle`: each field with what it is now.
pub(super) fn bundle_fields(state: &State, bundle: BundleId) -> anyhow::Result<Choice> {
    let live = live_bundle(state, bundle).map_err(|why| anyhow!(why))?;
    let fields = BundleField::ALL
        .into_iter()
        .map(|field| {
            let value = match field {
                BundleField::Text => "in $EDITOR".to_owned(),
                BundleField::State => live.state().to_string(),
                BundleField::Priority => live
                    .priority()
                    .map_or_else(|| "—".to_owned(), |priority| priority.to_string()),
            };
            (field, value)
        })
        .collect();
    Ok(Choice::BundleField {
        bundle,
        fields,
        index: 0,
    })
}

/// What asks for the new value of `field` of `bundle`: the states it can move to, or the
/// priorities starting on its own. `None` for the title and body, written in `$EDITOR`.
pub(super) fn bundle_asked(
    state: &State,
    bundle: BundleId,
    field: BundleField,
) -> anyhow::Result<Option<Prompt>> {
    let live = live_bundle(state, bundle).map_err(|why| anyhow!(why))?;
    Ok(Some(Prompt::Choose(match field {
        BundleField::Text => return Ok(None),
        BundleField::State => Choice::BundleState {
            bundle,
            states: BUNDLE_STATES
                .into_iter()
                .filter(|to| *to != live.state())
                .collect(),
            index: 0,
        },
        BundleField::Priority => {
            let priorities = vec![
                Some(Priority::P0),
                Some(Priority::P1),
                Some(Priority::P2),
                Some(Priority::P3),
                None,
            ];
            let index = position(&priorities, &live.priority());
            Choice::BundlePriority {
                bundle,
                priorities,
                index,
            }
        }
    })))
}

/// The event that moves `bundle` to `to`, as `wf bundle open`, `draft`, `done` and `cancel`
/// write it; or why not.
pub(super) fn move_bundle_event(
    state: &State,
    bundle: BundleId,
    to: BundleState,
) -> Result<EventBody, String> {
    let live = live_bundle(state, bundle)?;
    if live.state() == to {
        return Err(format!("#{} is already {to}", bundle.short()));
    }
    Ok(EventBody::BundleMoved(BundleMoved {
        bundle,
        to,
        because: None,
    }))
}

/// The event that archives `bundle`, as `wf bundle archive` writes it; or why not: only a done
/// or cancelled bundle is archived.
pub(super) fn archive_bundle_event(state: &State, bundle: BundleId) -> Result<EventBody, String> {
    let live = live_bundle(state, bundle)?;
    match live.state() {
        BundleState::Done | BundleState::Cancelled => Ok(EventBody::ItemArchived(ItemRef {
            item: bundle.into(),
        })),
        BundleState::Draft | BundleState::Open => Err(format!(
            "#{} is {}; only a done or cancelled bundle is archived",
            bundle.short(),
            live.state()
        )),
    }
}

/// The event that sets the priority of `bundle`; or why not.
pub(super) fn bundle_priority_event(
    state: &State,
    bundle: BundleId,
    priority: Option<Priority>,
) -> Result<EventBody, String> {
    let live = live_bundle(state, bundle)?;
    if live.priority() == priority {
        return Err(format!(
            "#{} is already {}",
            bundle.short(),
            priority.map_or_else(|| "without a priority".to_owned(), |p| p.to_string())
        ));
    }
    Ok(EventBody::BundleEdited(BundleEdited {
        bundle,
        changes: vec![BundleChange::Priority(priority)],
    }))
}

/// Asks for the new value of `field` of `bundle`, or edits its title and body in `$EDITOR`: what
/// differs from the draft as it was opened, as [`edit_task`] does.
fn edit_bundle(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    bundle: BundleId,
    field: BundleField,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    if let Some(prompt) = bundle_asked(workspace.state(), bundle, field)? {
        return Ok(Outcome::Ask(prompt));
    }
    let current =
        BundleDraft::of(live_bundle(workspace.state(), bundle).map_err(|why| anyhow!(why))?);
    let markdown = opened_draft(kept.as_ref(), current.to_markdown()?);
    let opened = BundleDraft::from_markdown(&markdown)?;
    let unsent = Unsent::BundleText { bundle };
    Ok(write_draft(
        terminal,
        &markdown,
        kept,
        unsent,
        BundleDraft::from_markdown,
        |draft| {
            let live = live_bundle(workspace.state(), bundle).map_err(|why| anyhow!(why))?;
            let changes = draft.changes(&opened, live);
            if changes.is_empty() {
                return Ok("nothing changed".to_owned());
            }
            let body = EventBody::BundleEdited(BundleEdited { bundle, changes });
            let brought = moved_note(workspace.bring_target_of(&body)?);
            workspace.author_without_refresh(body)?;
            Ok(format!("edited #{}{brought}", bundle.short()))
        },
    ))
}

/// The priorities, and none, starting on the items' when they have the same.
fn priorities(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
    let (priorities, index) = united(items, |item| {
        let live = live_or_why(state, item)?;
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

/// The policy's review level for tasks, then all of its, starting on the items' when they have the
/// same.
fn review_levels(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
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
        default: policy(state).tasks.review.clone(),
    })
}

/// The policy's recovery level for tasks, then all of its, starting on the items' when they have
/// the same.
fn recovery_levels(state: &State, items: &[TaskId]) -> anyhow::Result<Choice> {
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
        default: policy(state).tasks.recovery.clone(),
    })
}

/// Where `value` is among `options`; the first when it is not.
fn position<T: PartialEq>(options: &[T], value: &T) -> usize {
    options
        .iter()
        .position(|option| option == value)
        .unwrap_or_default()
}

/// Those of `items` that are live; fails when none is, with why for each.
fn live_of<'a>(state: &'a State, items: &[TaskId]) -> anyhow::Result<Vec<&'a Task>> {
    let mut live = Vec::new();
    let mut refusals = Vec::new();
    for &item in items {
        match live_or_why(state, item) {
            Ok(item) => live.push(item),
            Err(why) => refusals.push(format!("#{}: {why}", item.short())),
        }
    }
    if live.is_empty() {
        bail!("{}", refusals.join("; "));
    }
    Ok(live)
}

/// Which of `items` hold a value, `holds` says for each.
fn held(items: &[&Task], holds: impl Fn(&Task) -> bool) -> HeldBy {
    match items.iter().filter(|item| holds(item)).count() {
        0 => HeldBy::None,
        count if count == items.len() => HeldBy::All,
        _ => HeldBy::Some,
    }
}

/// The labels of the live items, each marked by which of `items` have it.
fn labels(state: &State, items: &[TaskId]) -> anyhow::Result<SetInput> {
    let having = live_of(state, items)?;
    let known: BTreeSet<&Label> = state
        .live_tasks()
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
    let items = items.to_vec();
    Ok(set_input(Set::Labels { items }, members))
}

/// What the agents that take work offer, on the devices of their principal.
fn offered_for_work(state: &State) -> BTreeSet<Requirement> {
    state
        .agents()
        .filter(|(_, agent)| agent.roles.contains(AgentRole::Work))
        .flat_map(|(id, agent)| {
            let hardware = state
                .devices()
                .filter(|device| device.principal == id.principal && device.removed.is_none())
                .filter_map(|device| device.profile)
                .flat_map(|profile| profile.hardware_requirements());
            agent.capabilities.iter().cloned().chain(hardware)
        })
        .collect()
}

/// The capabilities of the agents and the requirements of the live items.
fn known_requirements(state: &State) -> BTreeSet<&Requirement> {
    state
        .agents()
        .flat_map(|(_, agent)| agent.capabilities.iter())
        .chain(state.live_tasks().flat_map(|item| item.requires().values()))
        .collect()
}

/// The capabilities of the agents and the requirements of the live items, each marked by which
/// of `items` require it; with what the agents that take work offer.
fn requirements(state: &State, items: &[TaskId]) -> anyhow::Result<SetInput> {
    let having = live_of(state, items)?;
    let offered = offered_for_work(state);
    let members = known_requirements(state)
        .into_iter()
        .map(|requirement| {
            Member::new(
                requirement.to_string(),
                held(&having, |item| item.requires().contains(requirement)),
            )
        })
        .collect();
    let items = items.to_vec();
    Ok(set_input(Set::Requires { items, offered }, members))
}

fn set_input(set: Set, members: Vec<Member>) -> SetInput {
    SetInput {
        set,
        members,
        search: Input::default(),
        index: 0,
    }
}

/// Starts a session of `agent` on `item`.
fn start_agent(
    workspace: &mut Workspace,
    item: TaskId,
    agent: AgentName,
) -> anyhow::Result<String> {
    let pushed = push_targets(workspace);
    let session = workspace.start_session(agent.clone(), item, None)?;
    Ok(format!(
        "started {agent} on #{} ({}){pushed}",
        item.short(),
        session.short()
    ))
}

/// Pushes the principal's commits on the targets to wf's repository before an agent may start
/// from them, and says so after what the action did: `; main: pushed 2 commits to wf`. The header
/// goes on warning of commits that could not be pushed.
fn push_targets(workspace: &Workspace) -> String {
    workspace
        .follow_targets(Movable::Both)
        .into_iter()
        .map(|followed| moved_note(Some(followed)))
        .collect()
}

/// What moved, after what the action did.
fn moved_note(followed: Option<TargetFollowed>) -> String {
    match followed {
        Some(TargetFollowed::Moved(moved)) => format!("; {moved}"),
        Some(TargetFollowed::Apart(_)) | None => String::new(),
    }
}

fn stop_session(
    workspace: &mut Workspace,
    session: SessionId,
    note: Option<String>,
) -> anyhow::Result<String> {
    let blocker = workspace.stop_session(session, AfterStop::Block { note })?;
    let mut message = format!("stopped {}", session.short());
    if let (Some(blocker), Some(stopped)) = (blocker, workspace.state().session(session)) {
        message.push_str(&format!(
            "; answer blocker {} to let #{} go on",
            blocker.short(),
            stopped.task().short()
        ));
    }
    Ok(message)
}

/// The event that makes `change` to `item`, by the rules its choice offers by; or why `item`
/// is skipped: it is gone or archived, or it is there already.
pub(super) fn change_event(
    state: &State,
    item: TaskId,
    change: &TaskChange,
) -> Result<EventBody, String> {
    let live = live_or_why(state, item)?;
    let already = |is_there: bool, value: String| {
        if is_there {
            Err(format!("already {value}"))
        } else {
            Ok(())
        }
    };
    let of_policy = "the policy's".to_owned();
    let edit = match change {
        TaskChange::Move(to) => {
            if let Some(why) = unmovable(state, live, *to) {
                return Err(why);
            }
            return Ok(EventBody::TaskMoved(TaskMoved {
                task: item,
                to: *to,
                by_session: None,
                because: None,
            }));
        }
        TaskChange::Priority(priority) => {
            already(
                live.priority() == *priority,
                priority.map_or_else(|| "without a priority".to_owned(), |p| p.to_string()),
            )?;
            Change::Priority(*priority)
        }
        TaskChange::Review(level) => {
            already(
                live.review_level() == level.as_ref(),
                level.as_ref().map_or(of_policy, ToString::to_string),
            )?;
            Change::ReviewLevel(level.clone())
        }
        TaskChange::Recovery(level) => {
            already(
                live.recovery_level() == level.as_ref(),
                level.as_ref().map_or(of_policy, ToString::to_string),
            )?;
            Change::RecoveryLevel(level.clone())
        }
        TaskChange::Bundle(bundle) => {
            already(
                live.bundle() == *bundle,
                bundle.map_or_else(
                    || "in no bundle".to_owned(),
                    |bundle| format!("in #{}", bundle.short()),
                ),
            )?;
            Change::Bundle(*bundle)
        }
        TaskChange::Labels(toggled) => {
            let changes = set_changes(live.labels(), toggled, "labels")?;
            let changes = changes.into_iter().map(Change::Labels).collect();
            return Ok(EventBody::TaskEdited(TaskEdited {
                task: item,
                changes,
            }));
        }
        TaskChange::Requires(toggled) => {
            let changes = set_changes(live.requires(), toggled, "requirements")?;
            let changes = changes.into_iter().map(Change::Requires).collect();
            return Ok(EventBody::TaskEdited(TaskEdited {
                task: item,
                changes,
            }));
        }
        TaskChange::Archive => {
            return match live.state() {
                TaskState::Done | TaskState::Cancelled => {
                    Ok(EventBody::ItemArchived(ItemRef { item: item.into() }))
                }
                TaskState::Draft | TaskState::Open | TaskState::Active | TaskState::Review => {
                    Err(format!("{}, not done or cancelled", live.state()))
                }
            };
        }
    };
    Ok(EventBody::TaskEdited(TaskEdited {
        task: item,
        changes: vec![edit],
    }))
}

/// What `toggled` changes of `set`, an item's `field`: the values put on that it lacks, and
/// those taken off that it has, as of the adds it has of them. Why the item is skipped when
/// nothing changes.
fn set_changes<T: Clone + Ord>(
    set: &AddWinsSet<T>,
    toggled: &[Toggled<T>],
    field: &str,
) -> Result<Vec<SetChange<T>>, String> {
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
        return Err(format!("its {field} are so already"));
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

/// Writes `body` once the target it gives work to is there, and says what that moved.
fn author_work(workspace: &mut Workspace, body: EventBody) -> anyhow::Result<String> {
    let brought = moved_note(workspace.bring_target_of(&body)?);
    workspace.author(body)?;
    Ok(brought)
}

/// Makes `change` to each of `items` that can take it, with an event each, and says what it
/// did. Fails only when it changed nothing for an error.
fn change_tasks(
    workspace: &mut Workspace,
    items: &[TaskId],
    change: &TaskChange,
) -> anyhow::Result<String> {
    let events: Vec<(TaskId, Result<EventBody, String>)> = items
        .iter()
        .map(|item| (*item, change_event(workspace.state(), *item, change)))
        .collect();
    let opens = *change == TaskChange::Move(TaskState::Open);
    let mut pushed = if opens && events.iter().any(|(_, event)| event.is_ok()) {
        push_targets(workspace)
    } else {
        String::new()
    };
    let fates: Vec<(TaskId, Fate)> = events
        .into_iter()
        .map(|(item, event)| {
            let fate = match event {
                Ok(body) => match author_work(workspace, body) {
                    Ok(brought) => {
                        pushed.push_str(&brought);
                        Fate::Changed
                    }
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
/// each that failed and why. An error when none changed: `nothing changed: #abc (already done)`.
pub(super) fn summary(change: &TaskChange, fates: Vec<(TaskId, Fate)>) -> anyhow::Result<String> {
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
    if changed.is_empty() {
        let failed = failed
            .iter()
            .map(|(name, error)| format!("{name} failed: {}", Report::of(error).line()));
        let why: Vec<String> = skipped.into_iter().chain(failed).collect();
        bail!("nothing changed: {}", why.join(", "));
    }
    let who = match &changed[..] {
        [one] => one.clone(),
        many => many.len().to_string(),
    };
    let level = |level: Option<String>| level.unwrap_or_else(|| "the policy's".to_owned());
    let mut parts = vec![match change {
        TaskChange::Move(to) => format!("moved {who} to {to}"),
        TaskChange::Priority(priority) => format!(
            "set the priority of {who} to {}",
            priority.map_or_else(|| "none".to_owned(), |p| p.to_string())
        ),
        TaskChange::Review(review) => format!(
            "set the review of {who} to {}",
            level(review.as_ref().map(ToString::to_string))
        ),
        TaskChange::Recovery(recovery) => format!(
            "set the recovery of {who} to {}",
            level(recovery.as_ref().map(ToString::to_string))
        ),
        TaskChange::Labels(_) => format!("changed the labels of {who}"),
        TaskChange::Requires(_) => format!("changed the requirements of {who}"),
        TaskChange::Bundle(Some(bundle)) => format!("put {who} in #{}", bundle.short()),
        TaskChange::Bundle(None) => format!("took {who} out of its bundle"),
        TaskChange::Archive => format!("archived {who}"),
    }];
    if !skipped.is_empty() {
        parts.push(format!("skipped {}", skipped.join(", ")));
    }
    parts.extend(
        failed
            .iter()
            .map(|(name, error)| format!("{name} failed: {}", Report::of(error).line())),
    );
    // The dashboard lists no archived item, so it says how to bring one back.
    if *change == TaskChange::Archive {
        parts.push("`wf task unarchive` undoes it".to_owned());
    }
    Ok(parts.join("; "))
}

/// Writes a new task in `$EDITOR`, as `wf task add` does without a title, with `bundle` in its
/// front matter if one is given. An empty title creates nothing.
fn add_task(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    bundle: Option<BundleId>,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    let mut new_item = new_task(bundle);
    preset_priority(&mut new_item);
    let markdown = new_item.to_markdown()?;
    let mut settled = Ok(());
    let outcome = write_draft(
        terminal,
        &markdown,
        kept,
        Unsent::NewTask { bundle },
        NewTaskDraft::from_markdown,
        |new_item| {
            if new_item.draft.title.trim().is_empty() {
                return Ok("nothing created: the title is empty".to_owned());
            }
            let created = create_task(workspace, new_item)?;
            let what = format!("created #{}", created.task.short());
            settled = created.settled.with_context(|| format!("{what}, but"));
            Ok(format!("{what}{}", moved_note(created.brought)))
        },
    );
    // The task is there by now: its text is not kept to create it again.
    settled.map(|()| outcome)
}

/// The draft of a new task `n` opens, in `bundle` if one is given.
pub(super) fn new_task(bundle: Option<BundleId>) -> NewTaskDraft {
    NewTaskDraft {
        state: NewTaskDraft::DEFAULT_STATE,
        depends_on: BTreeSet::new(),
        draft: Draft {
            bundle: bundle.map(|bundle| bundle.short()),
            ..Draft::default()
        },
    }
}

/// Edits `item` in `$EDITOR`, as `wf task edit` does. What it edits is what differs from the draft
/// as it was opened, also for a text kept since, so what was changed elsewhere meanwhile stays.
fn edit_task(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    item: TaskId,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    let current = Draft::of(live(workspace.state(), item)?);
    let markdown = opened_draft(kept.as_ref(), current.to_markdown()?);
    let opened = Draft::from_markdown(&markdown)?;
    let unsent = Unsent::TaskText { item };
    Ok(write_draft(
        terminal,
        &markdown,
        kept,
        unsent,
        Draft::from_markdown,
        |draft| {
            let live = live(workspace.state(), item)?;
            let changes = draft_changes(workspace, live, &opened, &draft)?;
            if changes.is_empty() {
                return Ok("nothing changed".to_owned());
            }
            let body = EventBody::TaskEdited(TaskEdited {
                task: item,
                changes,
            });
            let brought = moved_note(workspace.bring_target_of(&body)?);
            workspace.author_without_refresh(body)?;
            Ok(format!("edited #{}{brought}", item.short()))
        },
    ))
}

/// Writes a new agent in `$EDITOR`, as `wf agent add` does without a harness. A draft left as it
/// was opened creates nothing.
fn add_agent(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    let new = NewAgentDraft {
        name: free_name(workspace.state()),
        draft: AgentDraft::default(),
    };
    let markdown = new.to_markdown()?;
    let parse = new_agent_parser(workspace, new);
    let mut settled = Ok(());
    let outcome = write_draft(
        terminal,
        &markdown,
        kept,
        Unsent::NewAgent,
        parse,
        |agent| {
            let Some(agent) = agent else {
                return Ok(NOTHING_CREATED.to_owned());
            };
            let defined = create_agent(workspace, agent)?;
            Ok(said_of(defined, &mut settled))
        },
    );
    settled.map(|()| outcome)
}

/// Edits `agent` in `$EDITOR`, as `wf agent edit` does without flags: what differs from the
/// draft as it was opened, as [`edit_task`] does.
fn edit_agent(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    agent: AgentId,
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    let current = agent_draft(workspace.state(), workspace.principal(), &agent)?;
    let markdown = opened_draft(kept.as_ref(), current.to_markdown()?);
    let opened = AgentDraft::from_markdown(&markdown)?;
    let unsent = Unsent::AgentText {
        agent: agent.clone(),
    };
    let mut settled = Ok(());
    let outcome = write_draft(
        terminal,
        &markdown,
        kept,
        unsent,
        |text| AgentDraft::from_markdown(text)?.edits(&opened),
        |edits| match save_agent_edits(workspace, &agent.name, edits)? {
            Some(defined) => Ok(said_of(defined, &mut settled)),
            None => Ok("nothing changed".to_owned()),
        },
    );
    settled.map(|()| outcome)
}

/// What to say of an agent that was defined. What failed after that goes into `settled`: the agent
/// is defined by then, so its text is not kept to define it again.
fn said_of(defined: Defined, settled: &mut anyhow::Result<()>) -> String {
    defined.said.unwrap_or_else(|error| {
        *settled = Err(error);
        String::new()
    })
}

/// The draft of `agent`, which only its principal edits.
pub(super) fn agent_draft(
    state: &State,
    own: PrincipalKey,
    agent: &AgentId,
) -> anyhow::Result<AgentDraft> {
    own_agent(state, own, agent).map(AgentDraft::of)
}

/// The edit menu of `agent`: each field with what it is now.
pub(super) fn agent_fields(
    state: &State,
    device: DeviceKey,
    own: PrincipalKey,
    agent: &AgentId,
) -> anyhow::Result<Choice> {
    let definition = own_agent(state, own, agent)?;
    let listed = |values: Vec<String>| {
        if values.is_empty() {
            "none".to_owned()
        } else {
            values.join(" ")
        }
    };
    let value = |field: AgentField| match field {
        AgentField::Model => (definition.model.clone()).unwrap_or_else(|| OWN_CHOICE.to_owned()),
        AgentField::Harness => definition.harness.to_string(),
        AgentField::Start => definition.autonomy.start.to_string(),
        AgentField::Permissions => definition.autonomy.permissions.to_string(),
        AgentField::Roles => listed(
            definition
                .roles
                .iter()
                .map(|role| role.to_string())
                .collect(),
        ),
        AgentField::Capabilities => {
            listed((definition.capabilities.iter().map(ToString::to_string)).collect())
        }
        AgentField::SessionsHere => {
            let profile = state.device_profile(device);
            match profile.and_then(|profile| Some((sessions_of(profile, &agent.name)?, profile))) {
                Some((sessions, profile)) => sessions_here(sessions, profile),
                None => "none".to_owned(),
            }
        }
        AgentField::Instructions => match &definition.instructions {
            Some(text) => crate::text::cut(text.lines().next().unwrap_or_default(), 40),
            None => "none".to_owned(),
        },
    };
    Ok(Choice::AgentField {
        agent: agent.clone(),
        fields: AgentField::ALL.map(|field| (field, value(field))).into(),
        index: 0,
    })
}

/// What asks for the new value of `field` of `agent`, starting on the one it has. `None` for the
/// instructions, which are written in `$EDITOR`.
pub(super) fn agent_asked(
    state: &State,
    device: DeviceKey,
    own: PrincipalKey,
    agent: &AgentId,
    field: AgentField,
) -> anyhow::Result<Option<Prompt>> {
    let definition = own_agent(state, own, agent)?;
    let choice = |edits: Vec<(AgentEdit, String)>, current: String| {
        let index = edits.iter().position(|(_, value)| *value == current);
        Prompt::Choose(Choice::AgentEdit {
            agent: agent.clone(),
            field,
            edits,
            index: index.unwrap_or_default(),
        })
    };
    let had = |has: bool| if has { HeldBy::All } else { HeldBy::None };
    Ok(Some(match field {
        AgentField::Model => Prompt::Model(ModelInput::new(
            agent.clone(),
            definition.harness.clone(),
            definition.model.clone(),
        )),
        AgentField::Harness => choice(
            KnownHarness::ALL
                .map(|harness| (AgentEdit::Harness(harness), harness.name().to_owned()))
                .into(),
            definition.harness.to_string(),
        ),
        AgentField::Start => choice(
            [StartMode::Manual, StartMode::Auto]
                .map(|start| (AgentEdit::Start(start), start.to_string()))
                .into(),
            definition.autonomy.start.to_string(),
        ),
        AgentField::Permissions => choice(
            [
                PermissionMode::Allow,
                PermissionMode::Ask,
                PermissionMode::Deny,
            ]
            .map(|mode| (AgentEdit::Permissions(mode), mode.to_string()))
            .into(),
            definition.autonomy.permissions.to_string(),
        ),
        AgentField::Roles => Prompt::Set(set_input(
            Set::Roles {
                agent: agent.clone(),
            },
            AgentRole::ALL
                .map(|role| Member::new(role.to_string(), had(definition.roles.contains(role))))
                .into(),
        )),
        AgentField::Capabilities => Prompt::Set(set_input(
            Set::Capabilities {
                agent: agent.clone(),
            },
            known_requirements(state)
                .into_iter()
                .map(|known| {
                    let has = definition.capabilities.contains(known);
                    Member::new(known.to_string(), had(has))
                })
                .collect(),
        )),
        AgentField::SessionsHere => {
            Prompt::Choose(sessions_choice(state.device_profile(device), agent))
        }
        AgentField::Instructions => return Ok(None),
    }))
}

/// How many sessions the device of `profile` runs of `agent` at once; `None` when it does not run
/// it.
fn sessions_of(profile: &DeviceProfile, agent: &AgentName) -> Option<NonZeroU32> {
    profile.agents.get(agent).copied().and_then(NonZeroU32::new)
}

/// `up to 4`, and the limit of the device of `profile` when that is lower.
fn sessions_here(sessions: NonZeroU32, profile: &DeviceProfile) -> String {
    let limit = profile.max_sessions;
    if limit < sessions.get() {
        format!("up to {sessions} (this device: {limit} in all)")
    } else {
        format!("up to {sessions}")
    }
}

/// At least this many sessions are offered, as the limit of the device can be raised later.
const SESSIONS_OFFERED: u32 = 8;

/// No list of sessions is longer than this, whatever the limit of the device is.
const MOST_SESSIONS_OFFERED: u32 = 64;

/// How many sessions of `agent` the device of `profile` can run, starting on how many it does. A
/// device without a profile runs one session at once, as `wf device edit` starts it.
fn sessions_choice(profile: Option<&DeviceProfile>, agent: &AgentId) -> Choice {
    let current = profile.and_then(|profile| sessions_of(profile, &agent.name));
    let limit = profile.map_or(1, |profile| profile.max_sessions);
    let offered = limit.clamp(SESSIONS_OFFERED, MOST_SESSIONS_OFFERED);
    let more = current.filter(|current| current.get() > offered);
    let options: Vec<(Option<NonZeroU32>, String)> = [(None, "none".to_owned())]
        .into_iter()
        .chain(
            (1..=offered)
                .filter_map(NonZeroU32::new)
                .chain(more)
                .map(|sessions| {
                    let label = if sessions.get() > limit {
                        format!("{sessions}  (this device: {limit} in all)")
                    } else {
                        sessions.to_string()
                    };
                    (Some(sessions), label)
                }),
        )
        .collect();
    let index = options
        .iter()
        .position(|(sessions, _)| *sessions == current);
    Choice::SessionsHere {
        agent: agent.clone(),
        options,
        index: index.unwrap_or_default(),
    }
}

/// The agent `name`, which is `agent` now, with `edit` made to it, and what to say of that.
pub(super) fn agent_edited(
    name: &AgentName,
    agent: &AgentDefinition,
    edit: &AgentEdit,
) -> anyhow::Result<(AgentDefinition, String)> {
    let mut edited = agent.clone();
    let what = match edit {
        AgentEdit::Harness(harness) => {
            let mut what = format!("set the harness of {name} to {}", harness.name());
            if agent.harness.as_str() != harness.name() {
                edited.harness = HarnessName::new(harness.name())?;
                if let Some(model) = edited.model.take() {
                    what.push_str(&format!(", and its model from {model} to {OWN_CHOICE}"));
                }
            }
            what
        }
        AgentEdit::Model(model) => {
            edited.model = model.clone();
            let model = model.as_deref().unwrap_or(OWN_CHOICE);
            format!("set the model of {name} to {model}")
        }
        AgentEdit::Start(start) => {
            edited.autonomy.start = *start;
            format!("set the start of {name} to {start}")
        }
        AgentEdit::Permissions(permissions) => {
            edited.autonomy.permissions = *permissions;
            format!("set the permissions of {name} to {permissions}")
        }
        AgentEdit::Roles(toggled) => {
            let mut roles = BTreeSet::from(edited.roles);
            for role in toggled {
                match role {
                    Toggled::On(role) => roles.insert(*role),
                    Toggled::Off(role) => roles.remove(role),
                };
            }
            edited.roles = AgentRoles::try_from(roles)?;
            format!("changed the roles of {name}")
        }
        AgentEdit::Capabilities(toggled) => {
            let capabilities = &mut edited.capabilities;
            for capability in toggled {
                match capability {
                    Toggled::On(on) if capabilities.contains(on) => {}
                    Toggled::On(on) => capabilities.push(on.clone()),
                    Toggled::Off(off) => capabilities.retain(|capability| capability != off),
                }
            }
            format!("changed the capabilities of {name}")
        }
    };
    Ok((edited, what))
}

/// What `agent` is now, which only its principal edits.
fn own_agent<'a>(
    state: &'a State,
    own: PrincipalKey,
    agent: &AgentId,
) -> anyhow::Result<&'a AgentDefinition> {
    if agent.principal != own {
        let principal = state.principal_label(&agent.principal);
        bail!(
            "only {principal} can edit {principal}/{}, as its principal",
            agent.name
        );
    }
    (state.agent(&agent.name, own)).with_context(|| format!("the agent {} was removed", agent.name))
}

/// The draft as it was opened that is being written in: the one `kept` was written in, or else
/// `current`.
fn opened_draft(kept: Option<&Kept>, current: String) -> String {
    kept.and_then(|kept| kept.opened.clone()).unwrap_or(current)
}

/// Has a draft written in `$EDITOR` until `parse` accepts it, from the text `kept` for `unsent`,
/// or else from `markdown`, then sends it with `send`, which says what that did. What was written
/// is there still when either fails.
fn write_draft<T>(
    terminal: &mut Terminal,
    markdown: &str,
    kept: Option<Kept>,
    unsent: Unsent,
    parse: impl Fn(&str) -> anyhow::Result<T>,
    send: impl FnOnce(T) -> anyhow::Result<String>,
) -> Outcome {
    let start = kept.map_or_else(|| markdown.to_owned(), |kept| kept.text);
    let latest = RefCell::new(start.clone());
    let draft = terminal.suspended(|| {
        edit_until_valid(&start, ".md", |text| {
            *latest.borrow_mut() = text.to_owned();
            parse(text)
        })
    });
    let mut text = latest.into_inner();
    if text == markdown {
        // Nothing was written.
        text.clear();
    }
    let kept = Kept {
        text,
        opened: Some(markdown.to_owned()),
    };
    Outcome::sent(draft.and_then(send), unsent, kept)
}

/// Has a text written in `$EDITOR`, starting from `start`, with `below` under it to read.
fn write_above(terminal: &mut Terminal, start: &str, below: &str) -> anyhow::Result<String> {
    let template = format!("{start}\n{SCISSORS}\n{below}");
    let text = terminal.suspended(|| edit_in_editor(&template, ".md"))?;
    Ok(above_scissors(&text))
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
    terminal: &mut Terminal,
    item: ItemId,
    text: String,
) -> Outcome {
    let title = workspace
        .state()
        .item(item)
        .map(|found| format!(" \"{}\"", found.title()))
        .unwrap_or_default();
    let below = format!("Your comment on #{}{title}\n", item.short());
    match write_above(terminal, &text, &below) {
        Ok(written) if written.is_empty() => {
            Outcome::Did("nothing written, no comment posted".to_owned())
        }
        Ok(written) => comment(workspace, item, written),
        Err(error) => Outcome::NotSent {
            unsent: Unsent::Comment { item },
            kept: text.into(),
            error,
        },
    }
}

/// Writes the comment that resolves a blocker in `$EDITOR`, starting from `text`.
fn resolve_in_editor(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    item: TaskId,
    blocker: CommentId,
    text: String,
) -> Outcome {
    let question = blocker_text(workspace, blocker);
    let below = format!(
        "Your answer to the blocker {} on #{}:\n\n{question}\n",
        blocker.short(),
        item.short()
    );
    match write_above(terminal, &text, &below) {
        Ok(written) if written.is_empty() => {
            Outcome::Did("nothing written, the blocker stays open".to_owned())
        }
        Ok(written) => resolve(workspace, item, blocker, written),
        Err(error) => Outcome::NotSent {
            unsent: Unsent::Answer { item, blocker },
            kept: text.into(),
            error,
        },
    }
}

fn page_diff(
    workspace: &Workspace,
    terminal: &mut Terminal,
    item: TaskId,
) -> anyhow::Result<String> {
    let git = workspace.repository()?;
    let work = task_work(workspace, &git, item)?;
    // The pager stays open on a short diff too, so quitting it goes back to the dashboard.
    terminal.suspended(|| git.show_diff(&work, &[], wf_vcs::Pager::StaysOpen))?;
    Ok(String::new())
}

/// Requests changes on the work of `item`, with the comments on lines drafted for its review.
/// Without a change request among them, the change requests are written in `$EDITOR` first, one
/// per line.
fn request_changes(
    workspace: &mut Workspace,
    terminal: &mut Terminal,
    item: TaskId,
    reviewed: Option<CommitId>,
    comments: &[LineComment],
    kept: Option<Kept>,
) -> anyhow::Result<Outcome> {
    let commit = submitted(workspace.state(), item, reviewed)?;
    let on_lines = comments
        .iter()
        .filter(|comment| comment.kind == CommentKind::ChangeRequest)
        .count();
    let mut changes = Vec::new();
    if on_lines == 0 {
        let start = kept.map(|kept| kept.text).unwrap_or_default();
        let below = format!(
            "The changes the work of #{} needs, one per line.\n",
            item.short()
        );
        let text = match write_above(terminal, &start, &below) {
            Ok(text) => text,
            Err(error) => {
                return Ok(Outcome::NotSent {
                    unsent: Unsent::Changes { item },
                    kept: start.into(),
                    error,
                });
            }
        };
        changes = text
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
    Ok(reviewed_or_failed(sent, item, &changes, || {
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
    }))
}

/// A review that failed after `drafts` of its comments on lines and `changes` of its written
/// change requests were posted.
struct PartlySent {
    drafts: usize,
    changes: usize,
    error: anyhow::Error,
}

/// What came of sending the review of `item`, for which `written` are the changes written in
/// `$EDITOR`.
fn reviewed_or_failed(
    sent: Result<(), PartlySent>,
    item: TaskId,
    written: &[String],
    what: impl FnOnce() -> String,
) -> Outcome {
    match sent {
        Ok(()) => Outcome::Reviewed { item, what: what() },
        Err(PartlySent {
            drafts,
            changes,
            error,
        }) => Outcome::ReviewFailed {
            item,
            posted: drafts,
            changes: written[changes..].join("\n"),
            error: if changes == 0 {
                error
            } else {
                error.context(format!(
                    "{changes} written change request{} stay posted",
                    plural(changes)
                ))
            },
        },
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
    item: TaskId,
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
        self.workspace
            .author_without_refresh(EventBody::Commented(Commented {
                kind: CommentKind::ChangeRequest,
                ..Commented::plain(self.item.into(), text)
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
) -> Result<(), PartlySent> {
    let mut sent = PartlySent {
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
    send().map_err(|error| PartlySent { error, ..sent })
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
    item: TaskId,
    comment: LineComment,
) -> anyhow::Result<String> {
    let location = comment.lines.location();
    let kind = comment.kind;
    workspace.author_without_refresh(EventBody::Commented(Commented {
        kind,
        lines: Some(comment.lines),
        ..Commented::plain(item.into(), comment.text)
    }))?;
    Ok(format!(
        "wrote a {} on {location} of #{}",
        kind.label(),
        item.short()
    ))
}

fn comment(workspace: &mut Workspace, item: ItemId, text: String) -> Outcome {
    let commented = EventBody::Commented(Commented::plain(item, text.clone()));
    let sent = workspace
        .author_without_refresh(commented)
        .map(|_| format!("commented on #{}", item.short()));
    Outcome::sent(sent, Unsent::Comment { item }, text)
}

fn mark_read(workspace: &mut Workspace, item: ItemId, unread: Unread) -> anyhow::Result<String> {
    workspace.mark_read(item, unread)?;
    Ok(crate::text::marked_read(item, unread))
}

/// Answers `blocker` with `text`. When someone resolved it first, that is what is said, and the
/// text is kept as a comment on the item.
fn resolve(workspace: &mut Workspace, item: TaskId, blocker: CommentId, text: String) -> Outcome {
    let answer = EventBody::Commented(Commented {
        resolves: vec![blocker],
        ..Commented::plain(item.into(), text.clone())
    });
    let Err(error) = workspace.author_without_refresh(answer) else {
        return Outcome::Did(format!("resolved {}", blocker.short()));
    };
    let resolved = match workspace.refresh() {
        Ok(()) => resolved_meanwhile(workspace.state(), item, blocker),
        Err(_) => None,
    };
    match resolved {
        Some(resolved) => Outcome::NotSent {
            unsent: Unsent::Comment { item: item.into() },
            kept: text.into(),
            error: anyhow!(resolved),
        },
        None => Outcome::NotSent {
            unsent: Unsent::Answer { item, blocker },
            kept: text.into(),
            error,
        },
    }
}

/// `@ada resolved the blocker on #k3f7ab meanwhile`, if `blocker` is resolved.
pub(super) fn resolved_meanwhile(
    state: &State,
    item: TaskId,
    blocker: CommentId,
) -> Option<String> {
    let comments = state.item(item.into())?.comments();
    let resolved = comments.get(&blocker)?.resolved()?;
    let who = comments.get(&resolved.by).map_or_else(
        || "someone".to_owned(),
        |comment| state.actor_label(&comment.by),
    );
    Some(format!(
        "{who} resolved the blocker on #{} meanwhile",
        item.short()
    ))
}

/// The commit the work of `item` was submitted as, if it is in review and what the principal
/// `reviewed`.
fn submitted(
    state: &State,
    item: TaskId,
    reviewed: Option<CommitId>,
) -> anyhow::Result<Option<CommitId>> {
    let (commit, _) = state
        .submission(item)
        .ok_or_else(|| anyhow!("#{} has no submitted work to review", item.short()))?;
    if commit != reviewed {
        return Err(advised(
            format!(
                "#{} was submitted again or its branch moved since you looked",
                item.short()
            ),
            Remedy::new("look at the diff again"),
        ));
    }
    // Checked before the comments of the review are posted, which would stay behind a refused
    // verdict.
    if state.live_state(item) != Some(TaskState::Review) {
        return Err(PolicyViolation::NotInReview(item).into());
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
        let item = apply(&mut state, create("Work")).id().into();
        assert!(submitted(&state, item, None).is_err(), "nothing submitted");

        let session = apply(&mut state, start_session("coder", item)).id().into();
        apply(&mut state, moved(item, TaskState::Review));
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
            Report::of(&refused)
                .line()
                .contains("look at the diff again"),
            "{refused}"
        );
        assert!(submitted(&state, item, None).is_err());

        apply(&mut state, moved(item, TaskState::Done));
        let refused = submitted(&state, item, Some(submitted_commit)).unwrap_err();
        assert!(refused.to_string().contains("not in review"), "{refused}");
    }

    #[test]
    fn an_item_a_work_session_holds_is_not_offered_to_open() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let apply = |state: &mut State, body| fixture.apply(state, 0, 1_000, body);
        apply(&mut state, define_agent("coder"));
        let item = apply(&mut state, create("Work")).id().into();
        let session = apply(&mut state, start_session("coder", item)).id().into();
        apply(&mut state, moved(item, TaskState::Active));
        let offered = |state: &State| {
            let Choice::State { states, .. } = states(state, &[item]).unwrap() else {
                panic!("not a choice of states");
            };
            states
        };
        assert_eq!(
            offered(&state),
            [TaskState::Draft, TaskState::Done, TaskState::Cancelled]
        );

        apply(&mut state, end_session(session, EndReason::Released));
        assert!(offered(&state).contains(&TaskState::Open));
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

    fn an_item() -> TaskId {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture
            .apply(&mut state, 0, 1_000, create("Work"))
            .id()
            .into()
    }

    fn failed_review(fail_at: usize) -> Result<(), PartlySent> {
        let mut sink = FakeSink { calls: 0, fail_at };
        let comments = [line_comment(), line_comment()];
        send_review(&mut sink, &comments, &written(), Verdict::RequestChanges)
    }

    fn written() -> [String; 1] {
        ["Rename it.".to_owned()]
    }

    #[test]
    fn a_review_that_fails_before_anything_is_posted_leaves_all_of_it_to_send() {
        let item = an_item();
        let outcome = reviewed_or_failed(failed_review(0), item, &written(), String::new);
        assert!(matches!(
            outcome,
            Outcome::ReviewFailed { posted: 0, changes, .. } if changes == "Rename it."
        ));
    }

    #[test]
    fn a_review_that_fails_after_drafts_were_posted_says_how_many() {
        let item = an_item();
        let Outcome::ReviewFailed { posted, .. } =
            reviewed_or_failed(failed_review(1), item, &written(), String::new)
        else {
            panic!("expected ReviewFailed");
        };
        assert_eq!(posted, 1);
    }

    #[test]
    fn a_review_that_fails_at_the_verdict_leaves_the_posted_change_requests_named() {
        let item = an_item();
        let Outcome::ReviewFailed {
            posted,
            changes,
            error,
            ..
        } = reviewed_or_failed(failed_review(3), item, &written(), String::new)
        else {
            panic!("expected ReviewFailed");
        };
        assert_eq!(posted, 2);
        assert_eq!(changes, "", "all of them were posted");
        assert!(format!("{error:#}").contains("1 written change request stay posted"));
    }

    #[test]
    fn a_review_that_goes_through_is_reviewed() {
        let item = an_item();
        let sent = failed_review(usize::MAX);
        let outcome = reviewed_or_failed(sent, item, &written(), || "approved".to_owned());
        assert!(matches!(outcome, Outcome::Reviewed { .. }));
    }

    #[test]
    fn a_change_that_failed_for_every_item_is_an_error_and_one_that_changed_some_names_those_that_failed()
     {
        let [first, second] = [TaskId::from_bytes([1; 32]), TaskId::from_bytes([2; 32])];
        let change = TaskChange::Move(TaskState::Done);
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
            skipped.unwrap_err().to_string(),
            format!("nothing changed: #{} (already done)", first.short())
        );
    }
}
