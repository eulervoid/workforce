//! The keys as the dashboard tells them: in the footer, in the keys popup, and as the buttons a
//! click presses.

use ratatui::crossterm::event::KeyCode;

use super::app::{Request, Target};

/// A key and what it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hint {
    /// The key as written: `esc`, `j/k`.
    pub label: &'static str,
    /// The key a click presses; `None` for a hint of more than one key, or of a mouse action.
    pub code: Option<KeyCode>,
    pub what: &'static str,
}

impl Hint {
    const fn key(label: &'static str, code: KeyCode, what: &'static str) -> Self {
        Self {
            label,
            code: Some(code),
            what,
        }
    }

    /// A hint of keys together, which no click presses.
    const fn keys(label: &'static str, what: &'static str) -> Self {
        Self {
            label,
            code: None,
            what,
        }
    }

    /// The hint as the footer says it.
    pub fn text(&self) -> String {
        format!("{} {}", self.label, self.what)
    }

    /// What a click on the hint does: what the key does, but for allow and deny, which answer
    /// `request`, the permission request the keys answer; allow asks for a second click. `None`
    /// for a hint no click presses.
    pub fn target(&self, request: Option<Request>) -> Option<Target> {
        if *self == ALLOW {
            return request.map(Target::Allow);
        }
        if *self == DENY {
            return request.map(Target::Deny);
        }
        Some(Target::Key {
            code: self.code?,
            key: self.label,
            what: self.what,
        })
    }
}

pub const ALLOW: Hint = Hint::key("a", KeyCode::Char('a'), "allow");
pub const DENY: Hint = Hint::key("d", KeyCode::Char('d'), "deny");
pub const ANSWER: Hint = Hint::key("r", KeyCode::Char('r'), "answer");
pub const ANSWER_IN_EDITOR: Hint = Hint::key("R", KeyCode::Char('R'), "in editor");
pub const REVIEW: Hint = Hint::key("v", KeyCode::Char('v'), "review");
pub const REVIEW_IN_DIFF: Hint = Hint::key("R", KeyCode::Char('R'), "review");
pub const DIFF: Hint = Hint::key("D", KeyCode::Char('D'), "diff");
pub const MARK_READ: Hint = Hint::key("M", KeyCode::Char('M'), "mark read");
pub const PULL_REQUEST: Hint = Hint::key("b", KeyCode::Char('b'), "pull request");

pub const RETRY_MERGE: Hint = Hint::key("t", KeyCode::Char('t'), "try merge");

pub const BACK: Hint = Hint::key("esc", KeyCode::Esc, "back");
pub const JUMP_BACK: Hint = Hint::keys("ctrl+o", "back from link");
pub const UNSELECT: Hint = Hint::key("esc", KeyCode::Esc, "unselect");
pub const CLEAR_FILTER: Hint = Hint::key("esc", KeyCode::Esc, "clear");
pub const OPEN: Hint = Hint::key("enter", KeyCode::Enter, "open");
pub const OPEN_SESSION: Hint = Hint::key("enter", KeyCode::Enter, "session");
pub const FOLD: Hint = Hint::key("enter", KeyCode::Enter, "fold");
pub const SCROLL: Hint = Hint::keys("j/k", "scroll");
pub const MOVE: Hint = Hint::keys("j/k", "move");
pub const EXTEND: Hint = Hint::keys("j/k", "extend");
pub const FOLLOW: Hint = Hint::key("G", KeyCode::Char('G'), "follow");
pub const ITEM: Hint = Hint::key("i", KeyCode::Char('i'), "item");
pub const NEXT_SESSION: Hint = Hint::key("n", KeyCode::Char('n'), "next session");
pub const FULL: Hint = Hint::key("f", KeyCode::Char('f'), "full");
pub const OPEN_DIFF: Hint = Hint::key("l", KeyCode::Char('l'), "diff");
pub const WORK_AT: Hint = Hint::key("w", KeyCode::Char('w'), "work at");
pub const SELECT: Hint = Hint::key("v", KeyCode::Char('v'), "select");
pub const COMMENT: Hint = Hint::key("c", KeyCode::Char('c'), "comment");
pub const CHANGE: Hint = Hint::key("r", KeyCode::Char('r'), "change");
pub const EDIT: Hint = Hint::key("e", KeyCode::Char('e'), "edit");
pub const DROP: Hint = Hint::key("d", KeyCode::Char('d'), "drop");
pub const FILE: Hint = Hint::keys("]/[", "file");
pub const PAGER: Hint = Hint::key("p", KeyCode::Char('p'), "pager");
pub const GROUP: Hint = Hint::key("o", KeyCode::Char('o'), "group");
pub const FILTER: Hint = Hint::key("/", KeyCode::Char('/'), "filter");
pub const CHANGE_FILTER: Hint = Hint::key("/", KeyCode::Char('/'), "change filter");
pub const READINESS: Hint = Hint::key("F", KeyCode::Char('F'), "ready");
pub const MARK: Hint = Hint::key("space", KeyCode::Char(' '), "mark");
pub const MARK_OVER: Hint = Hint::keys("J/K", "mark over");
pub const MOVE_MARKED: Hint = Hint::key("m", KeyCode::Char('m'), "move");
pub const PRIORITY: Hint = Hint::key("p", KeyCode::Char('p'), "priority");
pub const NEW: Hint = Hint::key("n", KeyCode::Char('n'), "new");
pub const EDIT_MARKED: Hint = Hint::key("E", KeyCode::Char('E'), "edit");
pub const EDIT_MENU: Hint = Hint::key("E", KeyCode::Char('E'), "menu");
pub const ARCHIVE: Hint = Hint::key("A", KeyCode::Char('A'), "archive");
pub const UNMARK: Hint = Hint::key("esc", KeyCode::Esc, "unmark");
pub const KEYS: Hint = Hint::key("?", KeyCode::Char('?'), "keys");

/// The keys of a place, under its title.
pub struct Section {
    pub title: &'static str,
    /// A row without a label goes on with the one before.
    pub hints: &'static [Hint],
}

/// Every key, by where it works, for the keys popup: the general keys, then those of each place.
pub const HELP: &[Section] = &[
    Section {
        title: "general",
        hints: &[
            Hint::keys("1-4 tab", "switch tabs, also shift-tab"),
            Hint::keys("j/k g/G", "move, top, end (and follow)"),
            Hint::keys("pgup/pgdn", "a page up, down"),
            Hint::keys("space", "a page down in a text"),
            Hint::keys("enter esc", "open, go back"),
            Hint::keys("H L", "one pane or both, also shift ←/→"),
            Hint::keys("wheel", "move what is under the pointer"),
            Hint::keys("ctrl+h/l", "scroll a wide table, as its wheel does"),
            Hint::keys("click", "pick a tab or an entry, again to open"),
            Hint::keys("", "follow a link, a key hint, a crumb"),
            Hint::keys("drag", "select text in a detail, copy it"),
            Hint::keys("mod-drag", "select text, as without the dashboard"),
            Hint::keys("", "mod is option in Terminal.app, iTerm2,"),
            Hint::keys("", "shift elsewhere"),
            Hint::keys("ctrl+o", "back to where a link was followed"),
            Hint::keys("n", "a new task in $EDITOR, not on Agents;"),
            Hint::keys("", "on a bundle or its task, in the bundle"),
            Hint::keys("/", "on the Log tab: filter the events"),
            Hint::keys("q ctrl+c", "quit, asks if a text would be lost"),
            Hint::keys("tmux", "focus-events on: dims when unfocused"),
        ],
    },
    Section {
        title: "item list",
        hints: &[
            Hint::keys("o O", "grouping, order"),
            Hint::keys("/ F", "filter by title or id, by readiness"),
            Hint::keys("//", "search title, body and comments"),
            Hint::keys(".", "hide or show done and cancelled"),
            Hint::keys("B", "bundles: titles, ids, hidden"),
            Hint::keys("space", "mark or unmark an item"),
            Hint::keys("J/K", "mark the items passed, also shift ↑/↓"),
            Hint::keys("", "m p E A then change every marked item"),
            Hint::keys("esc", "unmark them all, else clear the filter"),
        ],
    },
    Section {
        title: "selected bundle",
        hints: &[
            Hint::keys("m p", "move, priority"),
            Hint::keys("e E c", "$EDITOR, the edit menu, comment"),
            Hint::keys("A", "archive it, once done or cancelled"),
        ],
    },
    Section {
        title: "item view",
        hints: &[
            Hint::keys("enter l", "its session, or its diff without one"),
            Hint::keys("j/k", "scroll"),
        ],
    },
    Section {
        title: "selected item",
        hints: &[
            Hint::keys("s", "start a session, release a draft"),
            Hint::keys("c", "comment"),
            Hint::keys("e", "title and body in $EDITOR"),
            Hint::keys("m p", "move, priority"),
            Hint::keys("A", "archive it, once done or cancelled"),
            Hint::keys("E", "the edit menu: state, review, labels, …"),
            Hint::keys("", "pick with j/k enter, 1-9 or a click"),
            Hint::keys("labels", "type to search, enter marks or creates"),
            Hint::keys("", "enter with no text applies, esc drops"),
            Hint::keys("D", "the diff"),
            Hint::keys("w", "the work at a comment"),
            Hint::keys("b", "its pull request, in the browser"),
            Hint::keys("t", "try its merge now, after one failed"),
        ],
    },
    Section {
        title: "now",
        hints: &[
            Hint::keys("a d", "allow, deny a permission request"),
            Hint::keys("", "a opens one not yet read in full"),
            Hint::keys("", "a click on allow asks for a second"),
            Hint::keys("r R", "answer a blocker here, in $EDITOR"),
            Hint::keys("ctrl+g", "carry a comment or answer to $EDITOR"),
            Hint::keys("v", "review the work"),
            Hint::keys("M", "mark a draft, or mentions, read"),
        ],
    },
    Section {
        title: "agents",
        hints: &[
            Hint::keys("n", "a new agent in $EDITOR, from the list"),
            Hint::keys("e", "edit the agent, selected or open"),
            Hint::keys("E", "its edit menu: model, start, roles, …"),
            Hint::keys("model", "type to search, or to name one"),
        ],
    },
    Section {
        title: "transcript",
        hints: &[
            Hint::keys("enter f", "open or close one entry, all"),
            Hint::keys("i l", "item, diff"),
            Hint::keys("x", "stop the session"),
            Hint::keys("n", "an ended session: its item's next"),
        ],
    },
    Section {
        title: "diff",
        hints: &[
            Hint::keys("] [ enter", "next, previous file, fold one"),
            Hint::keys("v drag", "select lines, as vim's visual line"),
            Hint::keys("c r", "comment, request a change on them"),
            Hint::keys("e d", "edit, drop a comment of the review"),
            Hint::keys("R", "review, as v does elsewhere"),
            Hint::keys("p", "in git's pager, as `wf task diff`"),
            Hint::keys("i", "the item"),
        ],
    },
];
