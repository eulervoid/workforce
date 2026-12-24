//! What a key asks of the workforce or the terminal.

use std::num::NonZeroU32;

use wf_core::autonomy::{PermissionMode, StartMode};
use wf_core::id::{BundleId, CommentId, ItemId, SessionId, TaskId};
use wf_core::identity::AgentId;
use wf_core::inbox::Unread;
use wf_core::item::{BundleState, Priority, TaskState};
use wf_core::name::{AgentName, Label, RecoveryLevelName, Requirement, ReviewLevelName};
use wf_core::session::{AgentRole, CommitId};
use wf_harness::{KnownHarness, Permission};

use super::clickable::Request;
use super::prompt::{AgentField, BundleField, Field, Unsent, Written};
use crate::dashboard::diff::LineComment;

/// What a key asks of the workforce or the terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Quit,
    /// Puts text selected on screen on the clipboard, through the terminal.
    Copy(String),
    /// Answers a permission request, which the daemon refuses once it is not the oldest of its
    /// session.
    Permit {
        request: Request,
        answer: Permission,
    },
    /// A comment that resolves a blocker.
    Resolve {
        item: TaskId,
        blocker: CommentId,
        text: String,
    },
    /// Writes the comment that resolves a blocker in `$EDITOR`, starting from `text`.
    ResolveInEditor {
        item: TaskId,
        blocker: CommentId,
        text: String,
    },
    /// Posts the comments on lines of the review, then approves the work as of `reviewed`, which
    /// is refused when that is not what was submitted.
    Approve {
        item: TaskId,
        reviewed: Option<CommitId>,
        comments: Vec<LineComment>,
    },
    /// Posts the comments on lines of the review, then requests the changes. Without a change
    /// request among them, writes the change requests in `$EDITOR` first, one per line. Refused
    /// like [`Effect::Approve`] when `reviewed` is not what was submitted.
    RequestChanges {
        item: TaskId,
        reviewed: Option<CommitId>,
        comments: Vec<LineComment>,
    },
    /// Posts a comment about lines of the diff, while no review waits.
    PostLineComment {
        item: TaskId,
        comment: LineComment,
    },
    /// Writes a comment about lines of the diff in `$EDITOR`, starting from its text.
    LineCommentInEditor {
        item: TaskId,
        comment: LineComment,
        then: Written,
    },
    /// The work of an item through git, in its pager, for those who read diffs with their own
    /// tools, such as delta.
    PageDiff {
        item: TaskId,
    },
    /// Asks who starts work on an item: an agent, or the dispatcher for a draft.
    ChooseStart {
        item: TaskId,
    },
    /// Asks which field of the items to edit: the edit menu.
    ChooseField {
        items: Vec<TaskId>,
    },
    /// Asks which comment of an item to look at the work at, of those that show work.
    ChooseWorkAt {
        item: TaskId,
    },
    /// Writes a new task in `$EDITOR`, from the draft `wf task add` opens, in `bundle` if one is
    /// given, then creates it.
    AddTask {
        bundle: Option<BundleId>,
    },
    /// Edits a field of the items: the title and body of one in `$EDITOR`, as `wf task edit`
    /// does; any other by asking for its new value.
    Edit {
        items: Vec<TaskId>,
        field: Field,
    },
    /// Makes `change` to each of `items` that can take it, with an event of its own, and skips
    /// the others.
    Change {
        items: Vec<TaskId>,
        change: ItemChange,
    },
    /// Asks which field of a bundle to edit: its edit menu.
    ChooseBundleField {
        bundle: BundleId,
    },
    /// Edits a field of a bundle: its title and body in `$EDITOR`, as `wf bundle edit` does; its
    /// state or priority by asking for the new one.
    EditBundle {
        bundle: BundleId,
        field: BundleField,
    },
    /// Moves a bundle, as `wf bundle open`, `draft`, `done` and `cancel` do.
    MoveBundle {
        bundle: BundleId,
        to: BundleState,
    },
    SetBundlePriority {
        bundle: BundleId,
        priority: Option<Priority>,
    },
    /// Archives a done or cancelled bundle, as `wf bundle archive` does.
    ArchiveBundle {
        bundle: BundleId,
    },
    /// Writes a new agent in `$EDITOR`, from the draft `wf agent add` opens, then defines it.
    AddAgent,
    /// Edits an agent in `$EDITOR`, as `wf agent edit` does.
    EditAgent {
        agent: AgentId,
        /// The draft as it was opened that the text kept for the agent was written in, if one is
        /// kept ([`Unsent::AgentText`]).
        kept_from: Option<String>,
    },
    /// Asks which field of an agent to edit: its edit menu.
    ChooseAgentField {
        agent: AgentId,
    },
    /// Edits a field of an agent by asking for its new value; its instructions in the draft of
    /// [`Effect::EditAgent`].
    EditAgentField {
        agent: AgentId,
        field: AgentField,
    },
    /// Makes one change to an agent, as it is by then.
    ChangeAgent {
        agent: AgentId,
        edit: AgentEdit,
    },
    /// Sets how many sessions of an agent this device runs at once; `None` to run it no more.
    SetSessionsHere {
        agent: AgentId,
        sessions: Option<NonZeroU32>,
    },
    StartSession {
        item: TaskId,
        agent: AgentName,
    },
    /// Stops a session and leaves a blocker on its item, saying why with `note`.
    StopSession {
        session: SessionId,
        note: Option<String>,
    },
    Comment {
        item: ItemId,
        text: String,
    },
    /// Marks read what waits on `item`: the draft, the mentions on it up to the newest listed, or
    /// both.
    MarkRead {
        item: ItemId,
        unread: Unread,
    },
    /// Has the daemon try the merge of an item that failed again now, before its wait is over.
    RetryMerge {
        item: TaskId,
    },
    /// Opens the pull request at `url` in the browser.
    OpenPullRequest {
        url: String,
    },
    /// Writes a comment in `$EDITOR`, starting from `text`, then posts it.
    CommentInEditor {
        item: ItemId,
        text: String,
    },
}

impl Effect {
    /// What the text is written for, for an effect that has it written in `$EDITOR`: a text kept
    /// for the same is what it starts from.
    pub fn written_in_editor(&self) -> Option<Unsent> {
        match self {
            Effect::ResolveInEditor { item, blocker, .. } => Some(Unsent::Answer {
                item: *item,
                blocker: *blocker,
            }),
            Effect::CommentInEditor { item, .. } => Some(Unsent::Comment { item: *item }),
            Effect::LineCommentInEditor {
                item,
                comment,
                then: Written::Post | Written::Draft { replacing: None },
            } => Some(Unsent::LineComment {
                item: *item,
                lines: comment.lines.clone(),
            }),
            // Change requests on lines are sent instead of any written there.
            Effect::RequestChanges { item, comments, .. } => comments
                .iter()
                .all(|comment| !comment.kind.is_change_request())
                .then_some(Unsent::Changes { item: *item }),
            Effect::AddTask { bundle } => Some(Unsent::NewTask { bundle: *bundle }),
            Effect::Edit {
                items,
                field: Field::Text,
            } => match items[..] {
                [item] => Some(Unsent::TaskText { item }),
                _ => None,
            },
            Effect::EditBundle {
                bundle,
                field: BundleField::Text,
            } => Some(Unsent::BundleText { bundle: *bundle }),
            Effect::AddAgent => Some(Unsent::NewAgent),
            Effect::EditAgent { agent, kept_from } => {
                kept_from.as_ref().map(|opened| Unsent::AgentText {
                    agent: agent.clone(),
                    opened: opened.clone(),
                })
            }
            Effect::Quit
            | Effect::Copy(_)
            | Effect::Permit { .. }
            | Effect::Resolve { .. }
            | Effect::Approve { .. }
            | Effect::PostLineComment { .. }
            | Effect::LineCommentInEditor { .. }
            | Effect::PageDiff { .. }
            | Effect::ChooseStart { .. }
            | Effect::ChooseField { .. }
            | Effect::ChooseWorkAt { .. }
            | Effect::Edit { .. }
            | Effect::Change { .. }
            | Effect::ChooseBundleField { .. }
            | Effect::EditBundle { .. }
            | Effect::MoveBundle { .. }
            | Effect::SetBundlePriority { .. }
            | Effect::ArchiveBundle { .. }
            | Effect::ChooseAgentField { .. }
            | Effect::EditAgentField { .. }
            | Effect::ChangeAgent { .. }
            | Effect::SetSessionsHere { .. }
            | Effect::StartSession { .. }
            | Effect::StopSession { .. }
            | Effect::Comment { .. }
            | Effect::MarkRead { .. }
            | Effect::RetryMerge { .. }
            | Effect::OpenPullRequest { .. } => None,
        }
    }
}

/// A change the principal makes to one item or to several at once, the same for each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemChange {
    Move(TaskState),
    /// `None` for none.
    Priority(Option<Priority>),
    /// `None` for that of the item's type.
    Review(Option<ReviewLevelName>),
    /// `None` for that of the item's type.
    Recovery(Option<RecoveryLevelName>),
    /// Each item gets the labels put on and loses those taken off; it keeps the others as it has
    /// them.
    Labels(Vec<Toggled<Label>>),
    /// As [`ItemChange::Labels`], for the requirements.
    Requires(Vec<Toggled<Requirement>>),
    /// `None` to take items out of their bundle.
    Bundle(Option<BundleId>),
    /// Hides a done or cancelled item from the lists, as `wf task archive` does.
    Archive,
}

/// A change the principal makes to one field of an agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentEdit {
    /// Also leaves the model to the new harness, as the name of a model rarely fits another.
    Harness(KnownHarness),
    /// `None` for the harness's own choice.
    Model(Option<String>),
    Start(StartMode),
    Permissions(PermissionMode),
    /// The agent keeps the roles not named as it has them.
    Roles(Vec<Toggled<AgentRole>>),
    /// As [`AgentEdit::Roles`], for the capabilities.
    Capabilities(Vec<Toggled<Requirement>>),
}

/// A value of a set the principal puts on every item or agent changed, or takes off every one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toggled<T> {
    On(T),
    Off(T),
}
