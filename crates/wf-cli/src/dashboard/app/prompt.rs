//! What the footer asks for, and the keys typed while it does.

use ratatui::crossterm::event::{Event as TerminalEvent, KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeSet, HashMap};
use std::num::NonZeroU32;
use tui_input::backend::crossterm::EventHandler;
use tui_input::{Input, InputRequest};

use wf_core::event::{CommentKind, LineAnchor};
use wf_core::id::{BundleId, CommentId, ItemId, SessionId, TaskId};
use wf_core::identity::AgentId;
use wf_core::item::{BundleState, Priority, TaskState};
use wf_core::name::{AgentName, Label, RecoveryLevelName, Requirement, ReviewLevelName};
use wf_core::session::{AgentRole, NoRoles};

use super::effect::{AgentEdit, Effect, ItemChange, Toggled};
use super::models::ModelInput;
use super::nav::Scroll;
use super::{App, Status};
use crate::dashboard::diff::LineComment;
use crate::dashboard::snapshot::Detail;
use crate::report::Report;
use crate::view::BundleRefView;

/// Who starts work on an item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Starter {
    /// Release a draft: open it, and the dispatcher starts whoever is free.
    Dispatcher,
    Agent(AgentName),
}

/// What of an item the principal edits, in the order of the edit menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    /// The title and the body, in `$EDITOR`.
    Text,
    State,
    Priority,
    Review,
    Recovery,
    Labels,
    Requires,
    Bundle,
}

impl Field {
    pub const ALL: [Field; 8] = [
        Field::Text,
        Field::State,
        Field::Priority,
        Field::Review,
        Field::Recovery,
        Field::Labels,
        Field::Requires,
        Field::Bundle,
    ];

    /// The field as the edit menu names it.
    pub fn name(self) -> &'static str {
        match self {
            Field::Text => "title, body",
            Field::State => "move",
            Field::Priority => "priority",
            Field::Review => "review",
            Field::Recovery => "recovery",
            Field::Labels => "labels",
            Field::Requires => "requires",
            Field::Bundle => "bundle",
        }
    }
}

/// What of a bundle the principal edits, in the order of its edit menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BundleField {
    /// The title and the body, in `$EDITOR`.
    Text,
    State,
    Priority,
}

impl BundleField {
    pub const ALL: [BundleField; 3] =
        [BundleField::Text, BundleField::State, BundleField::Priority];

    /// The field as the edit menu names it.
    pub fn name(self) -> &'static str {
        match self {
            BundleField::Text => "title, body",
            BundleField::State => "move",
            BundleField::Priority => "priority",
        }
    }
}

/// What of an agent the principal edits, in the order of its edit menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentField {
    Model,
    Harness,
    Start,
    Permissions,
    Roles,
    Capabilities,
    /// How many of its sessions this device runs at once, which the device says, not the agent.
    SessionsHere,
    /// Written in `$EDITOR`, in the draft with every field.
    Instructions,
}

impl AgentField {
    pub const ALL: [AgentField; 8] = [
        AgentField::Model,
        AgentField::Harness,
        AgentField::Start,
        AgentField::Permissions,
        AgentField::Roles,
        AgentField::Capabilities,
        AgentField::SessionsHere,
        AgentField::Instructions,
    ];

    /// The field as the edit menu names it.
    pub fn name(self) -> &'static str {
        match self {
            AgentField::Model => "model",
            AgentField::Harness => "harness",
            AgentField::Start => "start",
            AgentField::Permissions => "permissions",
            AgentField::Roles => "roles",
            AgentField::Capabilities => "capabilities",
            AgentField::SessionsHere => "sessions here",
            AgentField::Instructions => "instructions",
        }
    }
}

/// One of a list of things to pick. A choice that changes items is for one, or for those marked;
/// for several, its options are those any of them can take.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Choice {
    /// Who starts work on an item.
    Start {
        item: TaskId,
        starters: Vec<Starter>,
        index: usize,
    },
    /// The state to move items to.
    State {
        items: Vec<TaskId>,
        states: Vec<TaskState>,
        index: usize,
    },
    /// The edit menu: which field of items to edit, each with what it is now.
    Field {
        items: Vec<TaskId>,
        fields: Vec<(Field, String)>,
        index: usize,
    },
    /// The priority of items; `None` for none.
    Priority {
        items: Vec<TaskId>,
        priorities: Vec<Option<Priority>>,
        index: usize,
    },
    /// The review level of items; `None` for `default`, the policy's for tasks.
    Review {
        items: Vec<TaskId>,
        levels: Vec<Option<ReviewLevelName>>,
        default: ReviewLevelName,
        index: usize,
    },
    /// The recovery level of items; `None` for `default`, the policy's for tasks.
    Recovery {
        items: Vec<TaskId>,
        levels: Vec<Option<RecoveryLevelName>>,
        default: RecoveryLevelName,
        index: usize,
    },
    /// The bundle to put items in; `None` to take them out of theirs.
    Bundle {
        items: Vec<TaskId>,
        bundles: Vec<Option<BundleRefView>>,
        index: usize,
    },
    /// The edit menu of a bundle: which field to edit, each with what it is now.
    BundleField {
        bundle: BundleId,
        fields: Vec<(BundleField, String)>,
        index: usize,
    },
    /// The state to move a bundle to.
    BundleState {
        bundle: BundleId,
        states: Vec<BundleState>,
        index: usize,
    },
    /// The priority of a bundle; `None` for none.
    BundlePriority {
        bundle: BundleId,
        priorities: Vec<Option<Priority>>,
        index: usize,
    },
    /// The edit menu of an agent: which field to edit, each with what it is now.
    AgentField {
        agent: AgentId,
        fields: Vec<(AgentField, String)>,
        index: usize,
    },
    /// The new value of `field` of an agent: the changes that give it, each with the value.
    AgentEdit {
        agent: AgentId,
        field: AgentField,
        edits: Vec<(AgentEdit, String)>,
        index: usize,
    },
    /// How many sessions of an agent this device runs at once, `None` for none, each with how it
    /// reads.
    SessionsHere {
        agent: AgentId,
        options: Vec<(Option<NonZeroU32>, String)>,
        index: usize,
    },
    /// The comment of an item whose work to look at, of those that show work, the newest first,
    /// each with what it reads as in the list.
    WorkAt {
        item: TaskId,
        comments: Vec<(CommentId, String)>,
        index: usize,
    },
}

/// What picking an option does.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Picked {
    /// Asks it of the workforce.
    Effect(Effect),
    /// Opens a detail.
    Open(Detail),
}

impl Choice {
    pub fn len(&self) -> usize {
        match self {
            Choice::Start { starters, .. } => starters.len(),
            Choice::State { states, .. } => states.len(),
            Choice::Field { fields, .. } => fields.len(),
            Choice::Priority { priorities, .. } => priorities.len(),
            Choice::Review { levels, .. } => levels.len(),
            Choice::Recovery { levels, .. } => levels.len(),
            Choice::Bundle { bundles, .. } => bundles.len(),
            Choice::BundleField { fields, .. } => fields.len(),
            Choice::BundleState { states, .. } => states.len(),
            Choice::BundlePriority { priorities, .. } => priorities.len(),
            Choice::AgentField { fields, .. } => fields.len(),
            Choice::AgentEdit { edits, .. } => edits.len(),
            Choice::SessionsHere { options, .. } => options.len(),
            Choice::WorkAt { comments, .. } => comments.len(),
        }
    }

    pub fn index(&self) -> usize {
        match self {
            Choice::Start { index, .. }
            | Choice::State { index, .. }
            | Choice::Field { index, .. }
            | Choice::Priority { index, .. }
            | Choice::Review { index, .. }
            | Choice::Recovery { index, .. }
            | Choice::Bundle { index, .. }
            | Choice::BundleField { index, .. }
            | Choice::BundleState { index, .. }
            | Choice::BundlePriority { index, .. }
            | Choice::AgentField { index, .. }
            | Choice::AgentEdit { index, .. }
            | Choice::SessionsHere { index, .. }
            | Choice::WorkAt { index, .. } => *index,
        }
    }

    pub(super) fn index_mut(&mut self) -> &mut usize {
        match self {
            Choice::Start { index, .. }
            | Choice::State { index, .. }
            | Choice::Field { index, .. }
            | Choice::Priority { index, .. }
            | Choice::Review { index, .. }
            | Choice::Recovery { index, .. }
            | Choice::Bundle { index, .. }
            | Choice::BundleField { index, .. }
            | Choice::BundleState { index, .. }
            | Choice::BundlePriority { index, .. }
            | Choice::AgentField { index, .. }
            | Choice::AgentEdit { index, .. }
            | Choice::SessionsHere { index, .. }
            | Choice::WorkAt { index, .. } => index,
        }
    }

    /// Whether its options are numbered, to be picked with their number.
    pub fn is_numbered(&self) -> bool {
        match self {
            Choice::Field { .. } | Choice::BundleField { .. } | Choice::AgentField { .. } => true,
            Choice::Start { .. }
            | Choice::Bundle { .. }
            | Choice::BundleState { .. }
            | Choice::BundlePriority { .. }
            | Choice::State { .. }
            | Choice::Priority { .. }
            | Choice::Review { .. }
            | Choice::Recovery { .. }
            | Choice::AgentEdit { .. }
            | Choice::SessionsHere { .. }
            | Choice::WorkAt { .. } => false,
        }
    }

    /// What picking the selected option does.
    pub(super) fn picked(self) -> Option<Picked> {
        match self {
            Choice::WorkAt {
                item,
                comments,
                index,
            } => Some(Picked::Open(Detail::WorkAt {
                item,
                comment: comments.get(index)?.0,
            })),
            Choice::AgentField {
                agent,
                fields,
                index,
            } => Some(match fields.get(index)?.0 {
                AgentField::Instructions => Picked::Effect(Effect::EditAgent { agent }),
                field @ (AgentField::Model
                | AgentField::Harness
                | AgentField::Start
                | AgentField::Permissions
                | AgentField::Roles
                | AgentField::Capabilities
                | AgentField::SessionsHere) => {
                    Picked::Effect(Effect::EditAgentField { agent, field })
                }
            }),
            Choice::Start { .. }
            | Choice::State { .. }
            | Choice::Field { .. }
            | Choice::Priority { .. }
            | Choice::Review { .. }
            | Choice::Recovery { .. }
            | Choice::Bundle { .. }
            | Choice::BundleField { .. }
            | Choice::BundleState { .. }
            | Choice::BundlePriority { .. }
            | Choice::AgentEdit { .. }
            | Choice::SessionsHere { .. } => self.asked().map(Picked::Effect),
        }
    }

    /// What picking the selected option asks of the workforce, for a choice that changes it.
    fn asked(self) -> Option<Effect> {
        let change = |items, change| Effect::Change { items, change };
        match self {
            Choice::Start {
                item,
                starters,
                index,
            } => Some(match starters.into_iter().nth(index)? {
                Starter::Dispatcher => change(vec![item], ItemChange::Move(TaskState::Open)),
                Starter::Agent(agent) => Effect::StartSession { item, agent },
            }),
            Choice::State {
                items,
                states,
                index,
            } => Some(change(items, ItemChange::Move(*states.get(index)?))),
            Choice::Field {
                items,
                fields,
                index,
            } => Some(Effect::Edit {
                items,
                field: fields.get(index)?.0,
            }),
            Choice::Priority {
                items,
                priorities,
                index,
            } => Some(change(items, ItemChange::Priority(*priorities.get(index)?))),
            Choice::Review {
                items,
                levels,
                index,
                ..
            } => Some(change(
                items,
                ItemChange::Review(levels.into_iter().nth(index)?),
            )),
            Choice::Recovery {
                items,
                levels,
                index,
                ..
            } => Some(change(
                items,
                ItemChange::Recovery(levels.into_iter().nth(index)?),
            )),
            Choice::Bundle {
                items,
                bundles,
                index,
            } => Some(change(
                items,
                ItemChange::Bundle(bundles.get(index)?.as_ref().map(|bundle| bundle.id)),
            )),
            Choice::BundleField {
                bundle,
                fields,
                index,
            } => Some(Effect::EditBundle {
                bundle,
                field: fields.get(index)?.0,
            }),
            Choice::BundleState {
                bundle,
                states,
                index,
            } => Some(Effect::MoveBundle {
                bundle,
                to: *states.get(index)?,
            }),
            Choice::BundlePriority {
                bundle,
                priorities,
                index,
            } => Some(Effect::SetBundlePriority {
                bundle,
                priority: *priorities.get(index)?,
            }),
            Choice::AgentEdit {
                agent,
                edits,
                index,
                ..
            } => Some(Effect::ChangeAgent {
                agent,
                edit: edits.into_iter().nth(index)?.0,
            }),
            Choice::SessionsHere {
                agent,
                options,
                index,
            } => Some(Effect::SetSessionsHere {
                agent,
                sessions: options.get(index)?.0,
            }),
            Choice::WorkAt { .. } | Choice::AgentField { .. } => None,
        }
    }
}

/// Which set the set input changes, and of what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Set {
    Labels {
        items: Vec<TaskId>,
    },
    /// The requirements, with what the agents that take work have: an item that
    /// requires anything else is never started.
    Requires {
        items: Vec<TaskId>,
        offered: BTreeSet<Requirement>,
    },
    /// The roles of an agent, which has at least one.
    Roles {
        agent: AgentId,
    },
    Capabilities {
        agent: AgentId,
    },
}

impl Set {
    pub fn name(&self) -> &'static str {
        match self {
            Set::Labels { .. } => "labels",
            Set::Requires { .. } => "requires",
            Set::Roles { .. } => AgentField::Roles.name(),
            Set::Capabilities { .. } => AgentField::Capabilities.name(),
        }
    }

    /// Whether the set can hold values that are not listed: the roles are all there are.
    fn takes_new(&self) -> bool {
        match self {
            Set::Labels { .. } | Set::Requires { .. } | Set::Capabilities { .. } => true,
            Set::Roles { .. } => false,
        }
    }

    /// Whether `value` is one the set can hold: why not, if it is not.
    fn check(&self, value: &str) -> Result<(), String> {
        match self {
            Set::Labels { .. } => Label::new(value).map(drop).map_err(|why| why.to_string()),
            Set::Requires { .. } | Set::Capabilities { .. } => {
                (Requirement::new(value).map(drop)).map_err(|why| why.to_string())
            }
            Set::Roles { .. } => {
                (value.parse::<AgentRole>().map(drop)).map_err(|why| why.to_string())
            }
        }
    }

    /// Whether no agent that takes work has the requirement `value`.
    pub fn is_unmet(&self, value: &str) -> bool {
        match self {
            Set::Labels { .. } | Set::Roles { .. } | Set::Capabilities { .. } => false,
            Set::Requires { offered, .. } => !offered.iter().any(|offer| offer.as_str() == value),
        }
    }

    /// What puts on every item or the agent, or takes off, the values of `members` the principal
    /// changed; `None` when they changed none.
    fn change(self, members: &[Member]) -> Option<Effect> {
        /// The values whose holders changed, as `parse` reads them: every value was checked
        /// when it was listed or typed. `None` when there are none.
        fn toggled<T, E>(
            members: &[Member],
            parse: impl Fn(&str) -> Result<T, E>,
        ) -> Option<Vec<Toggled<T>>> {
            let toggled: Vec<Toggled<T>> = members
                .iter()
                .filter(|member| member.wanted != member.had)
                .filter_map(|member| {
                    let value = parse(&member.value).ok()?;
                    match member.wanted {
                        HeldBy::All => Some(Toggled::On(value)),
                        HeldBy::None => Some(Toggled::Off(value)),
                        // Only a value some held is wanted by some: left as each has it.
                        HeldBy::Some => None,
                    }
                })
                .collect();
            (!toggled.is_empty()).then_some(toggled)
        }
        Some(match self {
            Set::Labels { items } => Effect::Change {
                items,
                change: ItemChange::Labels(toggled(members, |value| Label::new(value))?),
            },
            Set::Requires { items, .. } => Effect::Change {
                items,
                change: ItemChange::Requires(toggled(members, |value| Requirement::new(value))?),
            },
            Set::Roles { agent } => Effect::ChangeAgent {
                agent,
                edit: AgentEdit::Roles(toggled(members, str::parse)?),
            },
            Set::Capabilities { agent } => Effect::ChangeAgent {
                agent,
                edit: AgentEdit::Capabilities(toggled(members, |value| Requirement::new(value))?),
            },
        })
    }
}

/// How many of the items of the set input hold a value; an agent is one that all or none hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldBy {
    All,
    /// Some, not all: only with several items.
    Some,
    None,
}

/// A value of the set input: one known, or typed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub value: String,
    /// Which of the items hold it.
    pub had: HeldBy,
    /// Which are to hold it: as they had it until the principal toggles it, then all or none, or
    /// back to some for a value that some held.
    pub wanted: HeldBy,
}

impl Member {
    /// A value as the items hold it.
    pub fn new(value: String, had: HeldBy) -> Self {
        Self {
            value,
            had,
            wanted: had,
        }
    }

    /// Puts it on all, takes it off all, or for a value some held, leaves it as each has it.
    fn toggle(&mut self) {
        self.wanted = match self.wanted {
            HeldBy::All => HeldBy::None,
            HeldBy::None if self.had == HeldBy::Some => HeldBy::Some,
            HeldBy::None | HeldBy::Some => HeldBy::All,
        };
    }
}

/// A row of the set input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found<'a> {
    /// A known value that contains the search, by its place among all.
    Member(usize),
    /// The searched text, which no value is: enter creates it.
    New(&'a str),
}

/// The input for a set of items or of an agent, as one search field: the values known, marked by
/// whether all, some or none are to have them.
#[derive(Clone, Debug)]
pub struct SetInput {
    pub set: Set,
    pub members: Vec<Member>,
    /// What the values found contain; with no text, enter applies the marks.
    pub search: Input,
    /// The selected one of those found.
    pub index: usize,
}

impl SetInput {
    /// The rows the search finds: the values that contain it, and the text itself when no value
    /// is it, so that a value can be created that is part of another, if the set takes new ones.
    pub fn found(&self) -> Vec<Found<'_>> {
        let search = self.search.value().trim();
        let mut found: Vec<Found> = self
            .members
            .iter()
            .enumerate()
            .filter(|(_, member)| member.value.contains(search))
            .map(|(index, _)| Found::Member(index))
            .collect();
        if self.set.takes_new()
            && !search.is_empty()
            && !self.members.iter().any(|member| member.value == search)
        {
            found.push(Found::New(search));
        }
        found
    }

    /// Toggles the value of the row `index` found ([`Member::toggle`]), or creates it on all the
    /// items, and clears the search for the next, with the selection on that value. Why the value cannot be created, if
    /// it cannot.
    fn pick(&mut self, index: usize) -> Result<(), String> {
        let picked = match self.found().get(index).copied() {
            None => return Ok(()),
            Some(Found::Member(member)) => member,
            Some(Found::New(value)) => {
                self.set.check(value)?;
                let value = value.to_owned();
                self.members.push(Member::new(value, HeldBy::None));
                self.members.len() - 1
            }
        };
        self.members[picked].toggle();
        self.search.reset();
        // With no search, every value is found in its place.
        self.index = picked;
        Ok(())
    }

    /// Why the marks cannot be applied, if they cannot: an agent has at least one role.
    fn refused(&self) -> Option<String> {
        match self.set {
            Set::Roles { .. } => (self.members.iter())
                .all(|member| member.wanted == HeldBy::None)
                .then(|| NoRoles.to_string()),
            Set::Labels { .. } | Set::Requires { .. } | Set::Capabilities { .. } => None,
        }
    }

    /// What the marks change; `None` when they change nothing.
    fn applied(self) -> Option<Effect> {
        self.set.change(&self.members)
    }
}

/// What the footer asks for.
#[derive(Clone, Debug)]
pub enum Prompt {
    /// Text the lines of a list must have; it applies while it is typed.
    Filter {
        list: Filtered,
        input: Input,
    },
    /// The answer to a blocker.
    Answer {
        item: TaskId,
        blocker: CommentId,
        input: Input,
    },
    /// A verdict on the work of an item: approve, request changes or look at the diff first.
    Verdict {
        item: TaskId,
    },
    /// A comment on a task or a bundle.
    Comment {
        item: ItemId,
        input: Input,
    },
    /// A comment or change request about lines of the diff of an item.
    LineComment {
        item: TaskId,
        kind: CommentKind,
        lines: LineAnchor,
        then: Written,
        input: Input,
    },
    Choose(Choice),
    /// Which values a set of an item has.
    Set(SetInput),
    /// Which model an agent runs.
    Model(ModelInput),
    /// Why to stop a session, which costs the agent what it has not written down: enter stops
    /// it, with nothing typed too.
    Stop {
        session: SessionId,
        input: Input,
    },
    /// Whether to quit, which drops the drafts and texts not sent.
    Quit,
    /// The keys, scrolled by the keys that scroll a text, until any other key is pressed.
    Keys {
        scroll: Scroll,
    },
}

impl Prompt {
    /// The text typed so far, in a prompt for a text that is posted.
    pub(super) fn typed(&self) -> Option<&str> {
        match self {
            Prompt::Answer { input, .. }
            | Prompt::Comment { input, .. }
            | Prompt::LineComment { input, .. }
            | Prompt::Stop { input, .. } => {
                Some(input.value()).filter(|text| !text.trim().is_empty())
            }
            Prompt::Filter { .. }
            | Prompt::Verdict { .. }
            | Prompt::Choose(_)
            | Prompt::Set(_)
            | Prompt::Model(_)
            | Prompt::Quit
            | Prompt::Keys { .. } => None,
        }
    }
}

/// What becomes of a comment on lines once it is written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    /// It is posted, as no review waits to send it with.
    Post,
    /// It is a draft of the review, in place of the draft `replacing`.
    Draft { replacing: Option<usize> },
}

/// A list that can be filtered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filtered {
    Items,
    Log,
}

/// What a text that was not sent was written for, as it was left with esc or sending it failed:
/// writing for the same again brings it back, with `↑` in the footer, or in `$EDITOR` to start
/// from.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Unsent {
    Comment {
        item: ItemId,
    },
    Answer {
        item: TaskId,
        blocker: CommentId,
    },
    /// A comment or change request on lines of the diff of an item.
    LineComment {
        item: TaskId,
        lines: LineAnchor,
    },
    /// The changes a review requests, written in `$EDITOR`, one per line.
    Changes {
        item: TaskId,
    },
    /// A new task, as `n` writes it.
    NewTask {
        bundle: Option<BundleId>,
    },
    /// The title and body of a task, with its other fields.
    TaskText {
        item: TaskId,
    },
    /// The title and body of a bundle.
    BundleText {
        bundle: BundleId,
    },
    /// A new agent, as `n` writes it on the Agents tab.
    NewAgent,
    /// The fields and instructions of an agent.
    AgentText {
        agent: AgentId,
    },
    /// Why a session is stopped.
    StopNote {
        session: SessionId,
    },
}

/// A text that was not sent, as it was left.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    pub text: String,
    /// The draft as it was opened, for a text written in one: what was edited is what differs from
    /// it, also when the text is saved later, so that what was changed elsewhere meanwhile stays.
    pub opened: Option<String>,
}

impl From<String> for Kept {
    /// A text that was not written in a draft.
    fn from(text: String) -> Self {
        Self { text, opened: None }
    }
}

impl Unsent {
    /// The keys that bring the text back.
    fn keys(&self) -> &'static str {
        match self {
            Unsent::Comment { .. } | Unsent::LineComment { .. } => "c, then ↑",
            Unsent::Answer { .. } => "r, then ↑",
            Unsent::Changes { .. } => "the review, then r",
            Unsent::NewTask { .. } | Unsent::NewAgent => "n",
            Unsent::StopNote { .. } => "x, then ↑",
            Unsent::TaskText { .. } | Unsent::BundleText { .. } | Unsent::AgentText { .. } => "e",
        }
    }
}

/// What a key did to a prompt for a text that is posted.
enum Typed {
    /// The text goes on being typed.
    Typing,
    /// Esc, or enter with nothing typed.
    Cancelled,
    /// Ctrl-G: the text so far is to be finished in `$EDITOR`.
    InEditor(String),
    /// Enter: the text, trimmed, is posted.
    Sent(String),
}

/// Keeps what was typed in `input` for `written`, unless that is nothing.
fn keep_typed(input: &Input, unsent: &mut HashMap<Unsent, Kept>, written: Unsent) {
    if !input.value().trim().is_empty() {
        unsent.insert(written, input.value().to_owned().into());
    }
}

/// Puts the text kept for `written` into `input`, if one is kept.
fn bring_back(input: &mut Input, unsent: &HashMap<Unsent, Kept>, written: &Unsent) {
    if let Some(kept) = unsent.get(written) {
        *input = Input::new(kept.text.clone());
    }
}

/// Takes a key of a prompt for a text that is posted, written for `written`. Esc keeps what was
/// typed in `unsent`, `↑` in the empty input brings it back, and a text that is sent takes its
/// place: sending it puts it back there when it fails ([`App::not_sent`]). `written` is `None` for
/// a text that is kept elsewhere already, such as a draft of the review being edited: esc leaves
/// that as it was, and nothing goes into `unsent`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "crossterm's `KeyCode` has keys no binding uses"
)]
fn type_into(
    input: &mut Input,
    unsent: &mut HashMap<Unsent, Kept>,
    written: Option<Unsent>,
    key: KeyEvent,
) -> Typed {
    let text = input.value().trim().to_owned();
    match key.code {
        KeyCode::Esc => {
            if let Some(written) = written {
                keep_typed(input, unsent, written);
            }
            Typed::Cancelled
        }
        KeyCode::Up if input.value().is_empty() => {
            if let Some(written) = written {
                bring_back(input, unsent, &written);
            }
            Typed::Typing
        }
        KeyCode::Char('g') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            // With nothing typed, the editor starts from the text kept.
            if let Some(written) = written
                && !text.is_empty()
            {
                unsent.remove(&written);
            }
            Typed::InEditor(text)
        }
        KeyCode::Enter if text.is_empty() => Typed::Cancelled,
        KeyCode::Enter => {
            if let Some(written) = written {
                unsent.remove(&written);
            }
            Typed::Sent(text)
        }
        _ => {
            input.handle_event(&TerminalEvent::Key(key));
            Typed::Typing
        }
    }
}

impl App {
    /// `written`, written for `unsent`, could not be sent for `error`: it is kept, and the footer
    /// says so at `now_ms`, with the keys that bring it back.
    pub fn not_sent(&mut self, unsent: Unsent, written: Kept, error: &anyhow::Error, now_ms: u64) {
        if written.text.trim().is_empty() {
            self.action_failed(error, now_ms);
            return;
        }
        self.status = Some(Status::ActionFailed {
            error: format!(
                "{}\nyour text is kept: {}",
                Report::of(error).footer(),
                unsent.keys()
            ),
            at_ms: now_ms,
        });
        self.unsent
            .entry(unsent)
            .and_modify(|kept| kept.text = format!("{}\n\n{}", kept.text, written.text))
            .or_insert(written);
    }

    /// Pasted text: it goes into the prompt that is open, where a line break is a space as the
    /// prompts are one line; with none open, it is ignored rather than taken for keys. Whether
    /// there was a prompt to take it.
    pub fn paste(&mut self, text: &str) -> bool {
        let Some(
            Prompt::Filter { input, .. }
            | Prompt::Answer { input, .. }
            | Prompt::Comment { input, .. }
            | Prompt::LineComment { input, .. }
            | Prompt::Stop { input, .. }
            | Prompt::Set(SetInput { search: input, .. })
            | Prompt::Model(ModelInput { search: input, .. }),
        ) = &mut self.prompt
        else {
            return false;
        };
        for character in text.replace("\r\n", "\n").chars() {
            let character = if matches!(character, '\n' | '\r') {
                ' '
            } else {
                character
            };
            input.handle(InputRequest::InsertChar(character));
        }
        if let Some(Prompt::Set(SetInput { index, .. }) | Prompt::Model(ModelInput { index, .. })) =
            &mut self.prompt
        {
            *index = 0;
        }
        if let Some(Prompt::Filter { list, input }) = &self.prompt {
            let text = input.value().to_owned();
            match list {
                Filtered::Items => self.items.filter = text,
                Filtered::Log => {
                    self.log.scroll = Scroll::END;
                    self.log.filter = text;
                }
            }
        }
        true
    }

    /// Picks the selected option of `choice`: opens what it opens here, or returns what it asks
    /// of the workforce.
    pub(super) fn pick(&mut self, choice: Choice) -> Option<Effect> {
        match choice.picked()? {
            Picked::Effect(effect) => Some(effect),
            Picked::Open(detail) => {
                self.open(detail);
                None
            }
        }
    }

    /// A key while the footer asks for something: the prompt it leaves open, and what it asks of
    /// the workforce.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub(super) fn prompt_key(
        &mut self,
        prompt: Prompt,
        key: KeyEvent,
    ) -> (Option<Prompt>, Option<Effect>) {
        match prompt {
            Prompt::Filter { list, mut input } => {
                let filter = match list {
                    Filtered::Items => &mut self.items.filter,
                    Filtered::Log => {
                        // A line of the lines that matched is no place in those that match now.
                        self.log.scroll = Scroll::END;
                        &mut self.log.filter
                    }
                };
                match key.code {
                    KeyCode::Enter => (None, None),
                    KeyCode::Esc => {
                        filter.clear();
                        (None, None)
                    }
                    _ => {
                        input.handle_event(&TerminalEvent::Key(key));
                        *filter = input.value().to_owned();
                        (Some(Prompt::Filter { list, input }), None)
                    }
                }
            }
            Prompt::Answer {
                item,
                blocker,
                mut input,
            } => match type_into(
                &mut input,
                &mut self.unsent,
                Some(Unsent::Answer { item, blocker }),
                key,
            ) {
                Typed::Typing => (
                    Some(Prompt::Answer {
                        item,
                        blocker,
                        input,
                    }),
                    None,
                ),
                Typed::Cancelled => (None, None),
                Typed::InEditor(text) => (
                    None,
                    Some(Effect::ResolveInEditor {
                        item,
                        blocker,
                        text,
                    }),
                ),
                Typed::Sent(text) => (
                    None,
                    Some(Effect::Resolve {
                        item,
                        blocker,
                        text,
                    }),
                ),
            },
            Prompt::Comment { item, mut input } => {
                match type_into(
                    &mut input,
                    &mut self.unsent,
                    Some(Unsent::Comment { item }),
                    key,
                ) {
                    Typed::Typing => (Some(Prompt::Comment { item, input }), None),
                    Typed::Cancelled => (None, None),
                    Typed::InEditor(text) => (None, Some(Effect::CommentInEditor { item, text })),
                    Typed::Sent(text) => (None, Some(Effect::Comment { item, text })),
                }
            }
            Prompt::Verdict { item } => match key.code {
                KeyCode::Char('a') => {
                    let comments = self.drafts(item).to_vec();
                    if comments
                        .iter()
                        .any(|comment| comment.kind.is_change_request())
                    {
                        self.status = Some(Status::ActionFailed {
                            error: "the review has change requests: request changes, or drop them \
                                    in the diff"
                                .to_owned(),
                            at_ms: self.snapshot.now_ms,
                        });
                        return (None, None);
                    }
                    let reviewed = self.reviewed_commit(item);
                    (
                        None,
                        Some(Effect::Approve {
                            item,
                            reviewed,
                            comments,
                        }),
                    )
                }
                KeyCode::Char('r') => {
                    let comments = self.drafts(item).to_vec();
                    let reviewed = self.reviewed_commit(item);
                    (
                        None,
                        Some(Effect::RequestChanges {
                            item,
                            reviewed,
                            comments,
                        }),
                    )
                }
                // The diff is looked at before deciding.
                KeyCode::Char('D') => {
                    self.open(Detail::Diff(item));
                    (None, None)
                }
                KeyCode::Esc => (None, None),
                _ => (Some(Prompt::Verdict { item }), None),
            },
            Prompt::LineComment {
                item,
                kind,
                lines,
                then,
                mut input,
            } => {
                // A draft being edited is kept as a draft already.
                let written = match then {
                    Written::Draft { replacing: Some(_) } => None,
                    Written::Draft { replacing: None } | Written::Post => {
                        Some(Unsent::LineComment {
                            item,
                            lines: lines.clone(),
                        })
                    }
                };
                let outcome = type_into(&mut input, &mut self.unsent, written, key);
                let comment = |text: String| LineComment {
                    kind,
                    lines: lines.clone(),
                    text,
                };
                match outcome {
                    Typed::Typing => {
                        let prompt = Prompt::LineComment {
                            item,
                            kind,
                            lines,
                            then,
                            input,
                        };
                        (Some(prompt), None)
                    }
                    Typed::Cancelled => (None, None),
                    Typed::InEditor(text) => (
                        None,
                        Some(Effect::LineCommentInEditor {
                            item,
                            comment: comment(text),
                            then,
                        }),
                    ),
                    Typed::Sent(text) => match then {
                        Written::Post => (
                            None,
                            Some(Effect::PostLineComment {
                                item,
                                comment: comment(text),
                            }),
                        ),
                        Written::Draft { replacing } => {
                            self.drafted(item, comment(text), replacing);
                            (None, None)
                        }
                    },
                }
            }
            Prompt::Choose(mut choice) => {
                let last = choice.len().saturating_sub(1);
                let numbered = choice.is_numbered();
                let index = choice.index_mut();
                match key.code {
                    KeyCode::Down | KeyCode::Char('j') => *index = (*index + 1).min(last),
                    KeyCode::Up | KeyCode::Char('k') => *index = index.saturating_sub(1),
                    KeyCode::Enter => return (None, self.pick(choice)),
                    KeyCode::Esc => return (None, None),
                    KeyCode::Char(digit @ '1'..='9') if numbered => {
                        let picked = usize::from(digit as u8 - b'1');
                        if picked <= last {
                            *index = picked;
                            return (None, self.pick(choice));
                        }
                    }
                    _ => {}
                }
                (Some(Prompt::Choose(choice)), None)
            }
            Prompt::Set(input) => self.set_key(input, key),
            Prompt::Model(input) => self.model_key(input, key),
            Prompt::Stop { session, mut input } => match key.code {
                KeyCode::Enter => {
                    self.unsent.remove(&Unsent::StopNote { session });
                    let note =
                        Some(input.value().trim().to_owned()).filter(|note| !note.is_empty());
                    (None, Some(Effect::StopSession { session, note }))
                }
                KeyCode::Esc => {
                    keep_typed(&input, &mut self.unsent, Unsent::StopNote { session });
                    (None, None)
                }
                KeyCode::Up if input.value().is_empty() => {
                    bring_back(&mut input, &self.unsent, &Unsent::StopNote { session });
                    (Some(Prompt::Stop { session, input }), None)
                }
                _ => {
                    input.handle_event(&TerminalEvent::Key(key));
                    (Some(Prompt::Stop { session, input }), None)
                }
            },
            Prompt::Quit => match key.code {
                KeyCode::Char('y') => (None, Some(Effect::Quit)),
                KeyCode::Char('n') | KeyCode::Esc => (None, None),
                _ => (Some(Prompt::Quit), None),
            },
            Prompt::Keys { scroll } => match scroll.key(key, self.page()) {
                Some(scroll) => (Some(Prompt::Keys { scroll }), None),
                None => (None, None),
            },
        }
    }

    /// A key of the set input. Letters go into the search, as a value can have any of them, so
    /// the arrows move.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    fn set_key(&mut self, mut input: SetInput, key: KeyEvent) -> (Option<Prompt>, Option<Effect>) {
        match key.code {
            KeyCode::Esc => return (None, None),
            KeyCode::Down => {
                input.index = (input.index + 1).min(input.found().len().saturating_sub(1));
            }
            KeyCode::Up => input.index = input.index.saturating_sub(1),
            KeyCode::Enter if input.search.value().trim().is_empty() => match input.refused() {
                Some(why) => self.refuse(why),
                None => return (None, input.applied()),
            },
            KeyCode::Enter => {
                let index = input.index;
                self.pick_found(&mut input, index);
            }
            _ => {
                input.search.handle_event(&TerminalEvent::Key(key));
                input.index = 0;
            }
        }
        (Some(Prompt::Set(input)), None)
    }

    /// A key of the model input. Letters go into the search, so the arrows move.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    fn model_key(
        &mut self,
        mut input: ModelInput,
        key: KeyEvent,
    ) -> (Option<Prompt>, Option<Effect>) {
        let models = self.models.get(&input.harness);
        match key.code {
            KeyCode::Esc => return (None, None),
            KeyCode::Down => {
                let last = input.found(models).len().saturating_sub(1);
                input.index = (input.index + 1).min(last);
            }
            KeyCode::Up => input.index = input.index.saturating_sub(1),
            KeyCode::Enter => {
                let index = input.index;
                return (None, input.picked(models, index));
            }
            _ => {
                input.search.handle_event(&TerminalEvent::Key(key));
                input.index = 0;
            }
        }
        (Some(Prompt::Model(input)), None)
    }

    /// Picks the row `index` the set input finds; a value that cannot be created says why.
    pub(super) fn pick_found(&mut self, input: &mut SetInput, index: usize) {
        if let Err(error) = input.pick(index) {
            self.refuse(error);
        }
    }

    /// Says why what was asked for cannot be.
    fn refuse(&mut self, why: String) {
        self.status = Some(Status::ActionFailed {
            error: why,
            at_ms: self.snapshot.now_ms,
        });
    }
}
