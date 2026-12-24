//! What drawing shows of where a click can land, kept for the clicks and moves that follow.

use std::ops::Range;

use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Position, Rect};
use wf_core::id::{SessionId, TaskId};

use super::Tab;
use super::nav::{Scroll, TableId};
use crate::dashboard::snapshot::Detail;
use crate::dashboard::transcript_lines::EntryCursor;

/// What drawing showed: where the text with the keys and the list ended up, and what a click can
/// land on.
#[derive(Clone, Debug, Default)]
pub struct Drawn {
    pub detail: Option<DrawnDetail>,
    pub list_top: Option<usize>,
    /// The scroll of the keys, while they are open.
    pub keys: Option<Scroll>,
    pub clickable: Clickable,
    /// What is under the pointer.
    pub hovered: Option<Hovered>,
    /// The text the selection covers, as drawn.
    pub selected: Option<String>,
    /// The permission request whose text is on screen to its end, not only the row that names it.
    pub request: Option<Request>,
}

/// What drawing showed of the detail with the keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DrawnDetail {
    /// A text, at this scroll.
    Text(Scroll),
    /// The transcript of `session`, its lines in `area` at `scroll`, with the cursor on `cursor`.
    Transcript {
        session: SessionId,
        area: Rect,
        scroll: Scroll,
        cursor: EntryCursor,
    },
    /// A diff, its rows in `area` from `top`, with the cursor on the row `cursor`.
    Diff {
        area: Rect,
        top: usize,
        cursor: usize,
    },
}

/// What a click can land on that shows the pointer is over it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hovered {
    /// A link or a button: underlined, with its tip.
    Spot(Spot),
    /// The label of a tab: stronger than the other inactive tabs.
    Tab(Tab),
}

/// The options of a list to pick from as they are drawn, one on each row of `area`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawnOptions {
    pub area: Rect,
    /// The option on the top row, of a list too long to show whole.
    pub first: usize,
}

/// Where drawing put what a click can land on.
#[derive(Clone, Debug, Default)]
pub struct Clickable {
    /// The label of each tab in the header.
    pub tabs: Vec<(Tab, Rect)>,
    pub list: Option<ClickableList>,
    /// The detail beside the list, in a wide window.
    pub detail: Option<Rect>,
    /// The strip of the pane folded away, in a wide window that shows one.
    pub strip: Option<Rect>,
    /// The links in the text, and the buttons.
    pub spots: Vec<Spot>,
    /// The options of the choice, or the rows of the set or model input, on screen.
    pub options: Option<DrawnOptions>,
    /// The text of the detail on screen, which a drag selects.
    pub text: Option<DrawnText>,
}

impl Clickable {
    /// The link or button at `position`.
    pub fn spot(&self, position: Position) -> Option<&Spot> {
        self.spots.iter().find(|spot| spot.area.contains(position))
    }

    /// The link, button or tab at `position`.
    pub fn hovered(&self, position: Position) -> Option<Hovered> {
        if let Some(spot) = self.spot(position) {
            return Some(Hovered::Spot(spot.clone()));
        }
        self.tabs
            .iter()
            .find(|(_, label)| label.contains(position))
            .map(|(tab, _)| Hovered::Tab(*tab))
    }
}

/// A link or a button, where drawing put it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spot {
    pub target: Target,
    pub area: Rect,
}

/// What a click on a link or a button does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Opens a detail; `name` is how it was written: `#k3f9ab`, `@ada/grace`.
    Open { detail: Detail, name: String },
    /// Opens the diff of an item, as `D` does, from one of its commits.
    Diff { item: TaskId, commit: String },
    /// A key hint of the footer: does what its key does.
    Key {
        code: KeyCode,
        key: &'static str,
        what: &'static str,
    },
    /// A part of the breadcrumb: goes back to the first `depth` details opened.
    Back { depth: usize, name: String },
    /// Allows a permission request on a second click, so that a click that slipped allows
    /// nothing.
    Allow(Request),
    /// Denies a permission request at once.
    Deny(Request),
}

/// A permission request, as a click answers it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub session: SessionId,
    pub since_ms: u64,
}

/// How long a first click on allow waits for the second that confirms it.
pub const CONFIRM_LASTS_MS: u64 = 3_000;

/// A first click on allow, at `at_ms`, until a second confirms it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnconfirmedAllow {
    pub request: Request,
    pub at_ms: u64,
}

impl Target {
    /// What a click does, for the latest-event line while the pointer is over it.
    pub fn tip(&self) -> String {
        match self {
            Target::Open {
                detail: Detail::Session(_),
                name,
            } => format!("open the transcript of {name}"),
            Target::Open {
                detail: Detail::Diff(_),
                name,
            } => format!("open the diff of {name}"),
            Target::Open {
                detail: Detail::WorkAt { .. },
                name,
            } => format!("open the work at comment {name}"),
            Target::Open {
                detail: Detail::Item(_) | Detail::Bundle(_) | Detail::Agent(_) | Detail::Flag(_),
                name,
            } => format!("open {name}"),
            Target::Diff { commit, .. } => {
                let short = wf_core::session::short_commit(commit);
                format!("open the diff of {short}")
            }
            Target::Key { key, what, .. } => format!("{what} ({key})"),
            Target::Back { name, .. } => format!("back to {name}"),
            Target::Allow(_) => "allow the request: click twice".to_owned(),
            Target::Deny(_) => "deny the request".to_owned(),
        }
    }
}

/// A list as it is on screen.
#[derive(Clone, Debug)]
pub struct ClickableList {
    pub area: Rect,
    /// For each line on screen, from the top, the entry it shows by its place among the entries
    /// of the list; `None` for a line that is no entry, such as a heading.
    pub entries: Vec<Option<usize>>,
}

/// The text of a detail as drawn, which a drag selects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawnText {
    pub detail: Detail,
    /// Where its rows are, with the marks left of them.
    pub area: Rect,
    /// How many columns left of the text the dashboard marks rather than the text: the bar and
    /// the chevron of a transcript.
    pub marks: u16,
    /// The line of the text on the top row.
    pub top: usize,
    /// Its tables on screen that are too wide for it, from the top.
    pub tables: Vec<DrawnTable>,
}

/// A table wider than its view, as drawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DrawnTable {
    pub id: TableId,
    /// Its lines of the text, on screen or not.
    pub lines: Range<usize>,
    /// How many columns left of it stay where they are.
    pub indent: u16,
    /// How many columns it is scrolled to the right, of at most `last_scroll`.
    pub scroll: u16,
    pub last_scroll: u16,
}

impl DrawnTable {
    /// The column of the text shown at `column` of its rows on screen.
    fn text_column(&self, column: u16) -> u16 {
        if column < self.indent {
            column
        } else {
            column.saturating_add(self.scroll)
        }
    }

    /// Where on its rows on screen the column `column` of the text is; at the first one it
    /// shows for a column scrolled off to the left.
    pub fn shown_column(&self, column: u16) -> u16 {
        if column < self.indent {
            column
        } else {
            column.saturating_sub(self.scroll).max(self.indent)
        }
    }
}

impl DrawnText {
    /// The place in the text at `position`, kept to the rows drawn: above them is the start of
    /// the top row, below them the end of the bottom row.
    pub fn point(&self, position: Position) -> TextPoint {
        let area = self.area;
        let text_x = area.x + self.marks;
        let (row, column) = if position.y < area.top() {
            (0, 0)
        } else if position.y >= area.bottom() {
            (area.height.saturating_sub(1), u16::MAX)
        } else {
            (position.y - area.y, position.x.saturating_sub(text_x))
        };
        let line = self.top + usize::from(row);
        let column = match self.table_at(line) {
            Some(table) => table.text_column(column),
            None => column,
        };
        TextPoint { line, column }
    }

    /// The table too wide for its view that the line `line` is of.
    fn table_at(&self, line: usize) -> Option<&DrawnTable> {
        self.tables.iter().find(|table| table.lines.contains(&line))
    }

    /// The table too wide for its view under `position`.
    pub fn table_under(&self, position: Position) -> Option<&DrawnTable> {
        if !self.area.contains(position) {
            return None;
        }
        self.table_at(self.top + usize::from(position.y - self.area.y))
    }
}

/// A place in the text of a detail: a line of it as drawn, wrapped rows each a line, and a column
/// of that line, in a table scrolled sideways that of its whole line.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    pub line: usize,
    pub column: u16,
}

/// Text of a detail selected by a drag over it, held to its lines so that it stays on them as the
/// text scrolls.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub detail: Detail,
    /// Where the drag started.
    pub anchor: TextPoint,
    /// Where it is now.
    pub head: TextPoint,
    /// What it covers, as last drawn.
    pub text: String,
}

impl TextSelection {
    /// Where it starts and where it ends, both covered, in the order of the text.
    pub fn ends(&self) -> (TextPoint, TextPoint) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

/// What the left button of the mouse does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeftButton {
    #[default]
    Up,
    /// Pressed here and not dragged yet: a click when it is let go.
    Pressed(Position),
    /// Dragged over the text of a detail, which it selects.
    Selecting,
    /// Dragged from where it selects no text: what the press clicked takes the drag, as the
    /// lines of a diff do.
    Dragging,
}
