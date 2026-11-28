//! What a key asks of the workforce or the terminal.

use wf_core::id::{CommentId, ItemId, SessionId};
use wf_core::item::{ItemState, Priority};
use wf_core::name::{AgentName, Label, LaneName, RecoveryLevelName, Requirement, ReviewLevelName};
use wf_core::session::CommitId;
use wf_harness::Permission;

use super::clickable::Request;
use super::prompt::{Field, Written};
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
        item: ItemId,
        blocker: CommentId,
        text: String,
    },
    /// Writes the comment that resolves a blocker in `$EDITOR`, starting from `text`.
    ResolveInEditor {
        item: ItemId,
        blocker: CommentId,
        text: String,
    },
    /// Posts the comments on lines of the review, then approves the work as of `reviewed`, which
    /// is refused when that is not what was submitted.
    Approve {
        item: ItemId,
        reviewed: Option<CommitId>,
        comments: Vec<LineComment>,
    },
    /// Posts the comments on lines of the review, then requests the changes. Without a change
    /// request among them, writes the change requests in `$EDITOR` first, one per line. Refused
    /// like [`Effect::Approve`] when `reviewed` is not what was submitted.
    RequestChanges {
        item: ItemId,
        reviewed: Option<CommitId>,
        comments: Vec<LineComment>,
    },
    /// Posts a comment about lines of the diff, while no review waits.
    PostLineComment {
        item: ItemId,
        comment: LineComment,
    },
    /// Writes a comment about lines of the diff in `$EDITOR`, starting from its text.
    LineCommentInEditor {
        item: ItemId,
        comment: LineComment,
        then: Written,
    },
    /// The work of an item through git, in its pager, for those who read diffs with their own
    /// tools, such as delta.
    PageDiff {
        item: ItemId,
    },
    /// Asks who starts work on an item: an agent, or the dispatcher for a draft.
    ChooseStart {
        item: ItemId,
    },
    /// Asks which field of the items to edit: the edit menu.
    ChooseField {
        items: Vec<ItemId>,
    },
    /// Asks which comment of an item to look at the work at, of those that show work.
    ChooseWorkAt {
        item: ItemId,
    },
    /// Writes a new item in `$EDITOR`, from the draft `wf item add` opens, then creates it.
    AddItem,
    /// Edits a field of the items: the title and body of one in `$EDITOR`, as `wf item edit`
    /// does; any other by asking for its new value.
    Edit {
        items: Vec<ItemId>,
        field: Field,
    },
    /// Makes `change` to each of `items` that can take it, with an event of its own, and skips
    /// the others.
    Change {
        items: Vec<ItemId>,
        change: ItemChange,
    },
    StartSession {
        item: ItemId,
        agent: AgentName,
    },
    StopSession {
        session: SessionId,
    },
    Comment {
        item: ItemId,
        text: String,
    },
    /// Marks the mentions on `item` read up to the comment `up_to`, that one included.
    MarkMentionsRead {
        item: ItemId,
        up_to: CommentId,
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

/// A change the principal makes to one item or to several at once, the same for each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemChange {
    Move(ItemState),
    /// `None` for none.
    Priority(Option<Priority>),
    Lane(LaneName),
    /// `None` for that of the item's type.
    Review(Option<ReviewLevelName>),
    /// `None` for that of the item's type.
    Recovery(Option<RecoveryLevelName>),
    /// Each item gets the labels put on and loses those taken off; it keeps the others as it has
    /// them.
    Labels(Vec<Toggled<Label>>),
    /// As [`ItemChange::Labels`], for the requirements.
    Requires(Vec<Toggled<Requirement>>),
}

/// A value of a set the principal puts on every item changed, or takes off every one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Toggled<T> {
    On(T),
    Off(T),
}
