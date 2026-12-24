//! The state of the dashboard and what keys and the mouse do to it. Pure: what a key asks of the
//! workforce comes back as an [`Effect`], which the loop carries out.

use std::collections::{BTreeSet, HashMap};

use jiff::civil::Date;
use jiff::tz::TimeZone;
use ratatui::layout::Position;
use ratatui::style::Style;
use ratatui::text::Line;
use wf_core::graph::Readiness;
use wf_core::id::{BundleId, CommentId, HashId, ItemId, SessionId, TaskId};
use wf_core::identity::AgentId;
use wf_core::inbox::{InboxKind, Unread};
use wf_core::item::BundleState;
use wf_core::name::HarnessName;
use wf_core::search::{Query, SearchedText};
use wf_core::session::{CommitId, GitOid};
use wf_core::shown::ShownState;
use wf_daemon::proto::TranscriptCopy;
use wf_harness::TranscriptEntry;
use wf_vcs::diff::FileDiff;

use crate::report::Report;

mod clickable;
mod effect;
mod keys;
mod models;
mod mouse;
mod nav;
mod prompt;

pub use self::clickable::*;
pub use self::effect::*;
pub use self::models::*;
pub use self::nav::*;
pub use self::prompt::*;

use crate::cli::{TaskGrouping, TaskOrder};
use crate::dashboard::diff::{Changes, DiffPane, LineComment};
use crate::dashboard::draw;
use crate::dashboard::snapshot::{
    Detail, InView, InboxEntry, InboxKey, ItemListing, Listing, MentionEntry, MovedBack,
    SessionInfo, Snapshot, Wanted,
};
use crate::dashboard::transcript_lines::{self, TranscriptLines};
use crate::render;
use crate::theme;
use crate::transcript::{self, Format, Transcript, Verbosity, WideTables};
use crate::view::{BundleSummary, ItemSummary, SessionStatus};

/// `1 draft`, `2 drafts`: comments on lines written for a review.
pub fn drafts_label(drafts: usize) -> String {
    format!("{drafts} draft{}", if drafts == 1 { "" } else { "s" })
}

/// From this width the detail sits right of the list, instead of in its place.
pub const WIDE: u16 = 120;

/// How many columns a pane folded away keeps at its edge, in a wide window.
pub const STRIP: u16 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Now,
    Items,
    Agents,
    Log,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Now, Tab::Items, Tab::Agents, Tab::Log];

    pub fn name(self) -> &'static str {
        match self {
            Tab::Now => "Now",
            Tab::Items => "Items",
            Tab::Agents => "Agents",
            Tab::Log => "Log",
        }
    }

    pub fn key(self) -> char {
        match self {
            Tab::Now => '1',
            Tab::Items => '2',
            Tab::Agents => '3',
            Tab::Log => '4',
        }
    }

    fn index(self) -> usize {
        match self {
            Tab::Now => 0,
            Tab::Items => 1,
            Tab::Agents => 2,
            Tab::Log => 3,
        }
    }

    fn next(self) -> Tab {
        Tab::ALL[(self.index() + 1) % Tab::ALL.len()]
    }

    fn previous(self) -> Tab {
        Tab::ALL[(self.index() + Tab::ALL.len() - 1) % Tab::ALL.len()]
    }
}

/// Which items the Items tab lists, by their readiness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadinessFilter {
    All,
    Ready,
    Blocked,
    Stranded,
}

impl ReadinessFilter {
    fn next(self) -> Self {
        match self {
            ReadinessFilter::All => ReadinessFilter::Ready,
            ReadinessFilter::Ready => ReadinessFilter::Blocked,
            ReadinessFilter::Blocked => ReadinessFilter::Stranded,
            ReadinessFilter::Stranded => ReadinessFilter::All,
        }
    }

    fn accepts(self, readiness: Option<Readiness>) -> bool {
        match self {
            ReadinessFilter::All => true,
            ReadinessFilter::Ready => readiness == Some(Readiness::Ready),
            ReadinessFilter::Blocked => readiness == Some(Readiness::Blocked),
            ReadinessFilter::Stranded => readiness == Some(Readiness::Stranded),
        }
    }

    pub fn name(self) -> Option<&'static str> {
        match self {
            ReadinessFilter::All => None,
            ReadinessFilter::Ready => Some("ready"),
            ReadinessFilter::Blocked => Some("blocked"),
            ReadinessFilter::Stranded => Some("stranded"),
        }
    }
}

/// What the rows of the Items tab show of the bundle of their task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShownBundles {
    Hidden,
    /// Their titles, or their ids in a list too narrow for titles.
    Titles,
    Ids,
}

impl ShownBundles {
    /// What `B` shows next; a list too narrow for titles goes between hidden and ids.
    fn next(self, titles_fit: bool) -> Self {
        match self {
            ShownBundles::Hidden => ShownBundles::Titles,
            ShownBundles::Titles if titles_fit => ShownBundles::Ids,
            ShownBundles::Titles | ShownBundles::Ids => ShownBundles::Hidden,
        }
    }
}

/// The columns of a list from which its tasks can name their bundle by title: with
/// `blocked 0/5 P2` after it, 42 columns are left for the title of the task.
const BUNDLE_TITLES_FROM: u16 = 90;

/// Whether a list `width` wide has room for the titles of bundles.
pub fn bundle_titles_fit(width: u16) -> bool {
    width >= BUNDLE_TITLES_FROM
}

/// Whether the Items tab lists the finished tasks, those `done` or `cancelled`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishedTasks {
    Shown,
    Hidden,
}

impl FinishedTasks {
    fn toggled(self) -> Self {
        match self {
            FinishedTasks::Shown => FinishedTasks::Hidden,
            FinishedTasks::Hidden => FinishedTasks::Shown,
        }
    }

    /// Whether a task in `state` is listed.
    fn accepts(self, state: ShownState) -> bool {
        match self {
            FinishedTasks::Shown => true,
            FinishedTasks::Hidden => !state.is_terminal(),
        }
    }

    /// Whether a bundle in `state` is listed without a task under it.
    fn accepts_empty_bundle(self, state: BundleState) -> bool {
        match self {
            FinishedTasks::Shown => true,
            FinishedTasks::Hidden => !state.is_terminal(),
        }
    }
}

/// A row of the Items tab: a task, or while they are grouped by bundle, a bundle above its tasks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemRow {
    Task(TaskId),
    Bundle(BundleId),
}

impl ItemRow {
    pub(super) fn task(self) -> Option<TaskId> {
        match self {
            ItemRow::Task(task) => Some(task),
            ItemRow::Bundle(_) => None,
        }
    }
}

/// A group of the Items tab: its tasks under a heading, or under the row of their bundle.
#[derive(Debug)]
pub struct ListedGroup<'a> {
    pub heading: Heading<'a>,
    pub tasks: Vec<&'a ItemSummary>,
}

#[derive(Debug)]
pub enum Heading<'a> {
    /// The state or priority the tasks share, or `no bundle`.
    Named(&'a str),
    /// The bundle the tasks are in, a row of its own.
    Bundle(&'a BundleSummary),
}

/// `wf task list --group-by --sort`.
#[derive(Clone, Debug)]
pub struct ItemsTab {
    pub list: ListTab<ItemRow>,
    pub grouping: TaskGrouping,
    pub order: TaskOrder,
    /// Only items with all the words of this text in their title are listed, and the item whose
    /// id it starts; after [`FULL_TEXT`], with the words in their title, body or comments.
    pub filter: String,
    pub readiness: ReadinessFilter,
    pub finished: FinishedTasks,
    /// What the rows show of bundles, while they are not grouped by bundle.
    pub bundles: ShownBundles,
    /// The items marked to be changed at once. While any is, the list is in its marking mode:
    /// the cursor moves without marking, and the keys that change items change these.
    pub marked: BTreeSet<TaskId>,
    /// The run of `J`/`K` or shift ↓/↑ going on, if the last key was one of them.
    pub extending: Option<Extending>,
}

/// A run of `J`/`K` or shift ↓/↑, as a selection in a text editor: the items from where it
/// started to the cursor are marked, besides those marked before it, so going back unmarks again
/// what it marked.
#[derive(Clone, Debug)]
pub struct Extending {
    /// The row the cursor was on when the run started.
    pub anchor: ItemRow,
    /// What was marked before the run.
    pub before: BTreeSet<TaskId>,
}

/// What the Items filter starts with to search the full text of the items.
pub const FULL_TEXT: &str = "//";

/// What the Items filter `filter` searches, and its words without [`FULL_TEXT`].
pub fn items_filter(filter: &str) -> (SearchedText, &str) {
    match filter.strip_prefix(FULL_TEXT) {
        Some(words) => (SearchedText::FullText, words),
        None => (SearchedText::Title, filter),
    }
}

/// The groupings `o` goes through, in order.
const GROUPINGS: [TaskGrouping; 3] = [
    TaskGrouping::State,
    TaskGrouping::Bundle,
    TaskGrouping::Priority,
];

/// The orders `O` goes through, in order.
const ORDERS: [TaskOrder; 4] = [
    TaskOrder::Priority,
    TaskOrder::Created,
    TaskOrder::Merged,
    TaskOrder::State,
];

/// The event stream, as `wf log --follow` prints it.
#[derive(Clone, Debug)]
pub struct LogTab {
    /// One entry for each thing an event did, as `wf log --follow` prints it, the oldest first.
    pub entries: Vec<LogEntry>,
    pub scroll: Scroll,
    /// Only lines with this text are shown.
    pub filter: String,
    /// The details opened from links in the log, the latest on top, in its place.
    pub stack: Vec<Opened>,
    /// The stacks left by following a link from a detail, the latest last, for `ctrl+o`.
    pub jumped_from: Vec<Vec<Opened>>,
    /// The entries that pass the filter as drawn, kept until the filter or the width changes.
    shown: ShownLog,
}

/// One thing an event did, as the Log tab shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    /// The day it happened, which its text leaves out.
    day: Date,
    /// Its lines, styled with ANSI escapes.
    text: String,
    /// The text without styles and in lower case, for the filter.
    searched: String,
}

impl LogEntry {
    pub fn new(day: Date, text: String) -> Self {
        let searched = anstream::adapter::strip_str(&text)
            .to_string()
            .to_lowercase();
        Self {
            day,
            text,
            searched,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

/// Those of `entries` with the text `filter`, in any case.
fn passing<'a>(entries: &'a [LogEntry], filter: &str) -> impl Iterator<Item = &'a LogEntry> {
    let filter = filter.to_lowercase();
    entries
        .iter()
        .filter(move |entry| entry.searched.contains(&filter))
}

/// How many entries of a list pass its filters, of all it has: `12 of 48`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FilterCount {
    pub passing: usize,
    pub total: usize,
}

impl std::fmt::Display for FilterCount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} of {}", self.passing, self.total)
    }
}

/// The entries of the Log tab that pass its filter, parsed for drawing, under the date of each day.
#[derive(Clone, Debug, Default)]
pub struct ShownLog {
    /// The filter and the width these were made for.
    filter: String,
    width: usize,
    /// How many entries of the log were read for these, whether or not they passed: the log only
    /// grows, so the rest are added below.
    read: usize,
    /// The day of the last entry in these.
    day: Option<Date>,
    lines: Vec<Line<'static>>,
}

impl ShownLog {
    pub fn lines(&self) -> &[Line<'static>] {
        &self.lines
    }
}

/// How long the footer says what an action did or why it failed, unless a key is pressed first.
pub const STATUS_LASTS_MS: u64 = 5_000;

/// What the footer says instead of the latest event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// What an action did, said at `at_ms`, until the next key or [`STATUS_LASTS_MS`] later.
    Done { what: String, at_ms: u64 },
    /// Why an action failed, said at `at_ms`, until the next key or [`STATUS_LASTS_MS`] later.
    ActionFailed { error: String, at_ms: u64 },
    /// Why the workforce could not be read, until a refresh succeeds.
    RefreshFailed(String),
    /// Why a transcript could not be read, said at `at_ms`, until the next key or
    /// [`STATUS_LASTS_MS`] later: a transcript is read once, so nothing says when it is fine again.
    TranscriptFailed { error: String, at_ms: u64 },
}

pub struct App {
    pub snapshot: Snapshot,
    /// The transcripts of the sessions this machine runs, and of the session on screen, as far as
    /// they are read; that of a session of another device is read from the copy the daemon keeps.
    pub transcripts: HashMap<SessionId, Transcript>,
    /// What the copy of the transcript of each session of another device followed came to, as
    /// the daemon last said.
    pub transcript_copies: HashMap<SessionId, TranscriptCopy>,
    /// The lines of the transcripts as last drawn, kept so that drawing lays out only what was
    /// added since.
    pub transcript_lines: HashMap<SessionId, TranscriptLines>,
    /// The diffs opened, by item, kept with where their cursor is and the comments of the review
    /// being written while other details are on screen.
    pub diffs: HashMap<TaskId, DiffPane>,
    /// The work at the comments opened, by item and comment, with where their cursor is.
    pub work_at: HashMap<(TaskId, CommentId), DiffPane>,
    pub tab: Tab,
    pub now: ListTab<NowRow>,
    pub items: ItemsTab,
    pub agents: ListTab<AgentRow>,
    pub log: LogTab,
    pub prompt: Option<Prompt>,
    /// The texts left with esc or that could not be sent, by what they were written for, which
    /// writing for the same brings back. Sending a text drops it.
    pub unsent: HashMap<Unsent, String>,
    /// How much of a transcript is shown: everything, as `wf session watch --full` shows it, or
    /// cut short.
    pub verbosity: Verbosity,
    /// What the harnesses said of the models they offer, kept while the dashboard runs.
    pub models: HashMap<HarnessName, Models>,
    /// For every tab with a list, alike.
    pub split: Split,
    pub width: u16,
    pub height: u16,
    pub time_zone: TimeZone,
    pub status: Option<Status>,
    /// The moves back to `open` the daemon made since the dashboard started, the latest last, the
    /// footer warns of until a key or until their item is opened.
    pub moved_back: Vec<MovedBack>,
    /// What a click can land on, as last drawn.
    pub clickable: Clickable,
    /// Where the pointer was last reported.
    pub pointer: Option<Position>,
    /// The link, button or tab under the pointer, as last drawn.
    pub hovered: Option<Hovered>,
    pub unconfirmed_allow: Option<UnconfirmedAllow>,
    /// The permission request whose text is on screen to its end, as last drawn: the only one `a`
    /// allows.
    pub readable_request: Option<Request>,
    pub left_button: LeftButton,
    /// The text selected in the detail on screen, until a press, esc or another detail.
    pub selection: Option<TextSelection>,
    /// Whether the terminal pane the dashboard runs in is focused, as far as the terminal reports
    /// it; a terminal that does not report it counts as focused.
    pub terminal_focused: bool,
    /// What every cell has under what is drawn on it: the theme's text, on its background.
    pub base: Style,
}

impl App {
    pub fn new(snapshot: Snapshot, time_zone: TimeZone) -> Self {
        let mut app = Self {
            snapshot: Snapshot::default(),
            transcripts: HashMap::new(),
            transcript_copies: HashMap::new(),
            transcript_lines: HashMap::new(),
            diffs: HashMap::new(),
            work_at: HashMap::new(),
            tab: Tab::Now,
            now: ListTab::default(),
            items: ItemsTab {
                list: ListTab::default(),
                grouping: TaskGrouping::State,
                order: TaskOrder::Priority,
                filter: String::new(),
                readiness: ReadinessFilter::All,
                finished: FinishedTasks::Shown,
                bundles: ShownBundles::Hidden,
                marked: BTreeSet::new(),
                extending: None,
            },
            agents: ListTab::default(),
            log: LogTab {
                entries: Vec::new(),
                scroll: Scroll::END,
                filter: String::new(),
                stack: Vec::new(),
                jumped_from: Vec::new(),
                shown: ShownLog::default(),
            },
            prompt: None,
            unsent: HashMap::new(),
            verbosity: Verbosity::Abridged,
            models: HashMap::new(),
            split: Split::Both,
            width: 80,
            height: 24,
            time_zone,
            status: None,
            moved_back: Vec::new(),
            clickable: Clickable::default(),
            pointer: None,
            hovered: None,
            unconfirmed_allow: None,
            readable_request: None,
            left_button: LeftButton::Up,
            selection: None,
            terminal_focused: true,
            base: draw::base(theme::text(), theme::background()),
        };
        app.refresh(snapshot);
        app
    }

    /// Opens the dashboard on an item.
    pub fn open_item(&mut self, item: TaskId) {
        self.tab = Tab::Now;
        self.open(Detail::Item(item));
    }

    pub fn refresh(&mut self, snapshot: Snapshot) {
        self.snapshot = snapshot;
        self.settle();
    }

    /// Moves the clock of the snapshot on screen when nothing else changed.
    pub fn tick(&mut self, now_ms: u64) {
        self.snapshot.now_ms = now_ms;
        self.settle();
    }

    /// Lets what the app keeps follow the snapshot on screen.
    fn settle(&mut self) {
        self.take_posted();
        match self.status {
            Some(
                Status::Done { at_ms, .. }
                | Status::ActionFailed { at_ms, .. }
                | Status::TranscriptFailed { at_ms, .. },
            ) if self.snapshot.now_ms >= at_ms + STATUS_LASTS_MS => {
                self.status = None;
            }
            Some(
                Status::Done { .. }
                | Status::ActionFailed { .. }
                | Status::RefreshFailed(_)
                | Status::TranscriptFailed { .. },
            )
            | None => {}
        }
        // A first click on allow lapses after its time, or with its request.
        if let Some(unconfirmed) = self.unconfirmed_allow
            && !self.confirms(unconfirmed, unconfirmed.request)
        {
            self.unconfirmed_allow = None;
        }
        let rows = self.now_rows();
        self.now.update(&rows);
        // The rows of these tabs are only known while they are on screen.
        match self.tab {
            Tab::Items => {
                let rows = self.item_rows();
                self.items.list.update(&rows);
                self.keep_marks(&rows);
            }
            Tab::Agents => {
                let rows = self.agent_rows();
                self.agents.update(&rows);
            }
            Tab::Now | Tab::Log => {}
        }
        self.keep_diffs();
    }

    /// Lets go of the diffs that are not open in any tab, nor left there by following a link,
    /// but for those with a review being written: its comments are not to be lost to a closed
    /// diff.
    fn keep_diffs(&mut self) {
        let opened = [
            (&self.now.panes.stack, &self.now.panes.jumped_from),
            (
                &self.items.list.panes.stack,
                &self.items.list.panes.jumped_from,
            ),
            (&self.agents.panes.stack, &self.agents.panes.jumped_from),
            (&self.log.stack, &self.log.jumped_from),
        ];
        let stacks: Vec<&Vec<Opened>> = opened
            .into_iter()
            .flat_map(|(stack, jumped_from)| std::iter::once(stack).chain(jumped_from))
            .collect();
        self.diffs.retain(|item, pane| {
            !pane.drafts().is_empty()
                || stacks.iter().any(|stack| {
                    stack
                        .iter()
                        .any(|opened| opened.detail == Detail::Diff(*item))
                })
        });
        self.work_at.retain(|(item, comment), _| {
            let detail = Detail::WorkAt {
                item: *item,
                comment: *comment,
            };
            stacks
                .iter()
                .any(|stack| stack.iter().any(|opened| opened.detail == detail))
        });
    }

    /// Takes in what the detail on screen shows, when only the detail changed.
    pub fn refresh_detail(&mut self, in_view: Option<InView>) {
        self.snapshot.in_view = in_view;
        self.take_posted();
    }

    /// Hands the diff in view the comments on its lines in the log.
    fn take_posted(&mut self) {
        if let Some(InView::Diff { id, comments }) = &self.snapshot.in_view
            && let Some(pane) = self.diffs.get_mut(id)
        {
            pane.set_posted(comments);
        }
    }

    /// Says why the workforce could not be read, unless an action's failure is still unseen.
    pub fn refresh_failed(&mut self, error: &anyhow::Error) {
        self.fail_quietly(Status::RefreshFailed(Report::of(error).footer()));
    }

    /// Says why a transcript could not be read, unless an action's failure is still unseen.
    pub fn transcript_failed(&mut self, error: &anyhow::Error) {
        self.fail_quietly(Status::TranscriptFailed {
            error: Report::of(error).footer(),
            at_ms: self.snapshot.now_ms,
        });
    }

    fn fail_quietly(&mut self, failure: Status) {
        if !matches!(self.status, Some(Status::ActionFailed { .. })) {
            self.status = Some(failure);
        }
    }

    /// The workforce was read: what failed to read it is no longer true.
    pub fn refreshed(&mut self) {
        if matches!(self.status, Some(Status::RefreshFailed(_))) {
            self.status = None;
        }
    }

    /// Says why an action failed, at `now_ms`.
    pub fn action_failed(&mut self, error: &anyhow::Error, now_ms: u64) {
        self.status = Some(Status::ActionFailed {
            error: Report::of(error).footer(),
            at_ms: now_ms,
        });
    }

    /// Says what an action did, at `now_ms`.
    pub fn did(&mut self, what: String, now_ms: u64) {
        self.status = (!what.is_empty()).then_some(Status::Done {
            what,
            at_ms: now_ms,
        });
    }

    /// Says what a change of `items` did, at `now_ms`; they are marked no more, which ends the
    /// marking mode when they were all that were marked.
    pub fn changed(&mut self, items: &[TaskId], what: String, now_ms: u64) {
        self.items.marked.retain(|item| !items.contains(item));
        self.did(what, now_ms);
    }

    /// Warns of `moves` back to `open`, besides those it warns of already.
    pub fn warn(&mut self, moves: impl IntoIterator<Item = MovedBack>) {
        self.moved_back.extend(moves);
    }

    /// Asks the principal what `prompt` asks.
    pub fn ask(&mut self, prompt: Prompt) {
        match prompt {
            Prompt::Model(input) => self.ask_model(input),
            prompt => self.prompt = Some(prompt),
        }
    }

    pub fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
    }

    /// How many lines or rows a page moves: about what a detail shows.
    fn page(&self) -> usize {
        // Less the header, the counts, the rules, the latest event, the keys and the breadcrumb,
        // and a line kept from the page before.
        usize::from(self.height.saturating_sub(8).max(1))
    }

    pub fn is_wide(&self) -> bool {
        self.width >= WIDE
    }

    /// Whether the list and the detail are side by side: in a wide window, unless one is folded
    /// away.
    pub fn shows_both(&self) -> bool {
        self.is_wide() && self.split == Split::Both
    }

    /// How many columns the list takes beside the detail.
    pub fn list_width(&self) -> u16 {
        (self.width * 2 / 5).min(64)
    }

    /// How many columns the list on screen has, beside the detail or in its place.
    pub fn shown_list_width(&self) -> u16 {
        match (self.is_wide(), self.split) {
            (false, _) => self.width,
            (true, Split::Both) => self.list_width(),
            (true, Split::One) => self.width.saturating_sub(STRIP),
        }
    }

    /// How many columns the text of a detail has: what the list or the strip leave of the
    /// window, less the margin on the left and the padding column on the right.
    pub fn detail_width(&self) -> u16 {
        let pane = match (self.is_wide(), self.split) {
            (false, _) => self.width,
            (true, Split::Both) => self.width.saturating_sub(self.list_width() + 1),
            // The list folded away keeps one column: the detail's margin is the strip's other.
            (true, Split::One) => self.width.saturating_sub(STRIP - 1),
        };
        pane.saturating_sub(2)
    }

    /// Takes in what a session's agent wrote to its transcript since the last time.
    pub fn transcribed(&mut self, session: SessionId, entries: &[TranscriptEntry]) {
        let transcript = self.transcripts.entry(session).or_default();
        for entry in entries {
            transcript.push(entry);
        }
    }

    /// Takes in what the copy of the transcript of `session`, a session of another device, came
    /// to.
    pub fn copy_followed(&mut self, session: SessionId, now: TranscriptCopy) {
        self.transcript_copies.insert(session, now);
    }

    /// Lets go of the transcripts of sessions other than `sessions`.
    pub fn keep_transcripts(&mut self, sessions: &[SessionId]) {
        self.transcripts
            .retain(|session, _| sessions.contains(session));
        self.transcript_copies
            .retain(|session, _| sessions.contains(session));
        self.transcript_lines
            .retain(|session, _| sessions.contains(session));
    }

    /// Lays out the lines of the transcript of the session on screen that drawing has not seen
    /// yet, for the width of its text.
    pub fn lay_out_transcript(&mut self) {
        let Some(Opened {
            detail: Detail::Session(session),
            ..
        }) = self.on_screen()
        else {
            return;
        };
        let Some(InView::Session { info, .. }) = self.in_view_of(&Detail::Session(session)) else {
            return;
        };
        let Some(transcript) = self.transcripts.get(&session) else {
            return;
        };
        let layout = transcript::Layout::new(
            &info.agent_name,
            usize::from(self.detail_width().saturating_sub(transcript_lines::MARKS)).max(20),
            Format::Styled(WideTables::Unwrapped),
            self.verbosity,
            self.time_zone.clone(),
        );
        self.transcript_lines
            .entry(session)
            .or_insert_with(|| TranscriptLines::new(layout.clone()))
            .update(layout, transcript);
    }

    /// Hands the transcript wanted on screen the diffs of the changed files opened in it and not
    /// read yet: each as `read` finds it for the session, what it is against and the snapshot,
    /// or why it cannot be read; `None` to ask again later.
    pub fn read_changes(
        &mut self,
        mut read: impl FnMut(SessionId, GitOid, GitOid) -> Option<Result<Vec<FileDiff>, String>>,
    ) {
        let Some(Detail::Session(session)) = self.wanted().detail else {
            return;
        };
        let (Some(lines), Some(transcript)) = (
            self.transcript_lines.get_mut(&session),
            self.transcripts.get(&session),
        ) else {
            return;
        };
        for (block, snapshot, against) in lines.unread_changes(transcript) {
            if let Some(diff) = read(session, against, snapshot) {
                lines.read_changes(block, diff, transcript);
            }
        }
    }

    /// Takes in the entries of new events.
    pub fn logged(&mut self, entries: impl IntoIterator<Item = LogEntry>) {
        self.log.entries.extend(entries);
    }

    /// Takes `entries` in place of those of the Log tab: the same ones, wrapped to another width.
    pub fn log_wrapped_again(&mut self, entries: Vec<LogEntry>) {
        self.log.entries = entries;
        self.log.shown = ShownLog::default();
    }

    /// How many columns the Log tab has for text: the window less the margin on its left and the
    /// column kept off its right.
    pub fn log_width(&self) -> usize {
        usize::from(self.width.saturating_sub(2)).max(1)
    }

    /// Parses the entries of the Log tab that pass its filter, and breaks what is not wrapped, such
    /// as a line of code, where it is wider than the tab: only the new entries, unless the filter
    /// or the window changed. The whole log is in the tab, so this waits until it is on screen.
    pub fn lay_out_log(&mut self) {
        if self.tab != Tab::Log {
            return;
        }
        let width = self.log_width();
        let LogTab {
            entries,
            filter,
            shown,
            ..
        } = &mut self.log;
        if shown.filter != *filter || shown.width != width {
            *shown = ShownLog {
                filter: filter.clone(),
                width,
                ..ShownLog::default()
            };
        }
        let mut text = String::new();
        for entry in passing(&entries[shown.read..], filter) {
            if shown.day.replace(entry.day) != Some(entry.day) {
                text.push_str(&render::day_line(entry.day));
            }
            text.push_str(&entry.text);
        }
        shown.read = entries.len();
        shown.lines.extend(
            draw::ansi_text(&text)
                .lines
                .into_iter()
                .flat_map(|line| draw::break_line(line, width, draw::BreakAt::Spaces)),
        );
    }

    /// The lines of the Log tab that pass its filter, as [`App::lay_out_log`] parsed them.
    pub fn shown_log(&self) -> &ShownLog {
        &self.log.shown
    }

    /// The text the tab on screen is filtered by, empty while it isn't, after the key that
    /// shows how: `/`, or `//` for the full text of items; none for a tab that has no filter.
    pub fn tab_filter(&self) -> Option<(&'static str, &str)> {
        match self.tab {
            Tab::Items => Some(match items_filter(&self.items.filter) {
                (SearchedText::Title, words) => ("/", words),
                (SearchedText::FullText, words) => (FULL_TEXT, words),
            }),
            Tab::Log => Some(("/", &self.log.filter)),
            Tab::Now | Tab::Agents => None,
        }
    }

    /// How many entries of the tab on screen pass its filters, of all it has; none for a tab
    /// that has no filter.
    pub fn filter_count(&self) -> Option<FilterCount> {
        match self.tab {
            Tab::Items => Some(FilterCount {
                passing: self
                    .item_groups()
                    .iter()
                    .map(|group| group.tasks.len())
                    .sum(),
                total: self.snapshot.counts.live_items,
            }),
            Tab::Log => Some(FilterCount {
                passing: self.log_entries().count(),
                total: self.log.entries.len(),
            }),
            Tab::Now | Tab::Agents => None,
        }
    }

    /// The entries of the Log tab that pass its filter.
    pub fn log_entries(&self) -> impl Iterator<Item = &LogEntry> {
        passing(&self.log.entries, &self.log.filter)
    }

    /// The rows of the Now tab, in the order they are shown.
    pub fn now_rows(&self) -> Vec<NowRow> {
        let snapshot = &self.snapshot;
        let waiting = snapshot
            .waiting
            .iter()
            .map(|entry| NowRow::Waiting(entry.key()));
        let mentions = snapshot
            .mentions
            .iter()
            .map(|mention| NowRow::Mention(mention.comment));
        let working = snapshot
            .working
            .iter()
            .map(|session| NowRow::Session(session.id));
        let merging = snapshot
            .merging
            .iter()
            .map(|entry| NowRow::Merging(entry.item.id));
        let flagged = snapshot.flagged.iter().cloned().map(NowRow::Flag);
        waiting
            .chain(mentions)
            .chain(working)
            .chain(merging)
            .chain(flagged)
            .collect()
    }

    /// The groups of the Items tab with the tasks that pass its readiness filter, without the
    /// finished ones while those are hidden; empty groups are left out, but for the bundles while
    /// nothing is filtered, so that a new one is there to write tasks into. A finished bundle
    /// without a listed task is hidden with the finished tasks. The text filter is applied when
    /// the snapshot is taken, as `wf task search` does.
    pub fn item_groups(&self) -> Vec<ListedGroup<'_>> {
        let ItemsTab {
            readiness,
            finished,
            ..
        } = self.items;
        let accepts =
            |task: &&ItemSummary| readiness.accepts(task.readiness) && finished.accepts(task.state);
        let named = |name, tasks| ListedGroup {
            heading: Heading::Named(name),
            tasks,
        };
        let mut groups: Vec<ListedGroup<'_>> = match self.items.grouping {
            TaskGrouping::Bundle => {
                let mut tasks: Vec<&ItemSummary> = self
                    .snapshot
                    .items
                    .iter()
                    .flat_map(|group| group.items.iter().filter(accepts))
                    .collect();
                let filtered = self.items_filtered();
                let mut groups: Vec<ListedGroup<'_>> = self
                    .snapshot
                    .bundles
                    .iter()
                    .filter_map(|bundle| {
                        let (members, others) = tasks.iter().partition(|task| {
                            task.bundle.as_ref().map(|of| of.id) == Some(bundle.id)
                        });
                        tasks = others;
                        let group = ListedGroup {
                            heading: Heading::Bundle(bundle),
                            tasks: members,
                        };
                        let listed_empty = !filtered && finished.accepts_empty_bundle(bundle.state);
                        (listed_empty || !group.tasks.is_empty()).then_some(group)
                    })
                    .collect();
                groups.push(named("no_bundle", tasks));
                groups
            }
            TaskGrouping::State
            | TaskGrouping::Readiness
            | TaskGrouping::Label
            | TaskGrouping::Priority => self
                .snapshot
                .items
                .iter()
                .map(|group| {
                    let tasks = group.items.iter().filter(accepts).collect();
                    named(&group.group, tasks)
                })
                .collect(),
        };
        groups.retain(|group| match group.heading {
            Heading::Named(_) => !group.tasks.is_empty(),
            Heading::Bundle(_) => true,
        });
        groups
    }

    /// Whether the Items tab leaves out items, by readiness or by a search.
    pub fn items_filtered(&self) -> bool {
        self.items.readiness != ReadinessFilter::All || self.items_search().is_some()
    }

    /// What the Items tab searches for, when there is something to search for.
    fn items_search(&self) -> Option<Query> {
        let (searched, words) = items_filter(&self.items.filter);
        Query::parse(words, searched)
    }

    /// Unmarks the tasks that are not among `rows`, those listed: an action never touches a task
    /// the principal cannot see.
    fn keep_marks(&mut self, rows: &[ItemRow]) {
        self.items
            .marked
            .retain(|task| rows.contains(&ItemRow::Task(*task)));
    }

    /// The marked tasks, in the order of the list; none off the Items tab.
    pub fn marked_items(&self) -> Vec<TaskId> {
        if self.tab != Tab::Items {
            return Vec::new();
        }
        self.item_rows()
            .into_iter()
            .filter_map(ItemRow::task)
            .filter(|task| self.items.marked.contains(task))
            .collect()
    }

    /// The rows of the Items tab: each bundle above its tasks, and the tasks of the other groups.
    pub fn item_rows(&self) -> Vec<ItemRow> {
        self.item_groups()
            .into_iter()
            .flat_map(|group| {
                let bundle = match group.heading {
                    Heading::Bundle(bundle) => Some(ItemRow::Bundle(bundle.id)),
                    Heading::Named(_) => None,
                };
                bundle
                    .into_iter()
                    .chain(group.tasks.into_iter().map(|task| ItemRow::Task(task.id)))
            })
            .collect()
    }

    /// `agent` as the rows and the breadcrumb name it; one that was removed by its bare name.
    pub fn agent_name<'a>(&'a self, agent: &'a AgentId) -> &'a str {
        self.snapshot
            .agent_names
            .get(agent)
            .map_or(agent.name.as_str(), String::as_str)
    }

    /// The rows of the Agents tab: each agent, then its sessions.
    pub fn agent_rows(&self) -> Vec<AgentRow> {
        self.snapshot
            .agents
            .iter()
            .flat_map(|agent| {
                std::iter::once(AgentRow::Agent(agent.id.clone())).chain(
                    agent
                        .sessions
                        .iter()
                        .map(|session| AgentRow::Session(session.id)),
                )
            })
            .collect()
    }

    /// The detail a row of the Now tab opens. A session opens its item first, as on the Items
    /// tab, and the item its session. None for a row that says all there is to say.
    pub fn detail_of(&self, row: &NowRow) -> Option<Detail> {
        match row {
            NowRow::Waiting(key) => match self.waiting(key)? {
                InboxEntry::Permission { session, item, .. } => Some(
                    item.as_ref()
                        .map_or(Detail::Session(*session), |item| Detail::Item(item.id)),
                ),
                InboxEntry::Blocker { item, .. }
                | InboxEntry::Review { item, .. }
                | InboxEntry::Notice { item, .. }
                | InboxEntry::AtOrigin { item, .. } => Some(Detail::Item(item.id)),
                InboxEntry::Draft { item, .. } => Some(item.detail()),
                // The row says all there is to say.
                InboxEntry::MachineFault { .. }
                | InboxEntry::LostPush { .. }
                | InboxEntry::UnrelatedTarget { .. }
                | InboxEntry::MissingTarget { .. }
                | InboxEntry::RewrittenOrigin { .. } => None,
            },
            NowRow::Mention(comment) => Some(self.mention(*comment)?.item.detail()),
            NowRow::Session(session) => Some(
                self.session_info(*session)
                    .map_or(Detail::Session(*session), |info| Detail::Item(info.item)),
            ),
            NowRow::Merging(item) => Some(Detail::Item(*item)),
            // A flag about an item shows in the item's notice box.
            NowRow::Flag(flag) => Some(
                flag.item()
                    .map_or_else(|| Detail::Flag(flag.clone()), Detail::Item),
            ),
        }
    }

    /// The title and the paragraphs of markdown of the selected row of the Now tab, if it is one
    /// that opens no detail because its row says all there is to say, though a row may cut it
    /// short. Code in it is broken into lines of at most `width` columns.
    pub fn selected_notice(&self, width: usize) -> Option<(&str, Vec<String>)> {
        if self.tab != Tab::Now {
            return None;
        }
        let NowRow::Waiting(key) = self.now.selection.get()? else {
            return None;
        };
        match self.waiting(key)? {
            InboxEntry::MachineFault { title, notice } => Some((
                title,
                crate::view::fault_paragraphs(notice, &|at_ms| self.when(at_ms), width),
            )),
            InboxEntry::LostPush { title, what, .. }
            | InboxEntry::UnrelatedTarget { title, what, .. }
            | InboxEntry::MissingTarget { title, what, .. }
            | InboxEntry::RewrittenOrigin { title, what, .. } => Some((title, vec![what.clone()])),
            InboxEntry::Permission { .. }
            | InboxEntry::Blocker { .. }
            | InboxEntry::Review { .. }
            | InboxEntry::Draft { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::AtOrigin { .. } => None,
        }
    }

    /// The pull request at the origin of the item the item keys act on, while it is open.
    pub fn pull_request(&self) -> Option<&str> {
        let item = self.item_subject()?;
        self.snapshot
            .merging
            .iter()
            .filter(|entry| entry.item.id == item)
            .find_map(|entry| Some(entry.at_origin()?.url.as_str()))
    }

    /// The item the item keys act on, if this device could not merge it and is not trying to now.
    pub fn failed_merge(&self) -> Option<TaskId> {
        let item = self.item_subject()?;
        let failed = self.snapshot.waiting.iter().any(|entry| {
            matches!(
                entry,
                InboxEntry::Notice { item: failed, kind: InboxKind::CannotMerge, .. }
                    if failed.id == item
            )
        });
        let being_tried = self
            .snapshot
            .merging
            .iter()
            .any(|entry| entry.item.id == item && entry.at_origin().is_none());
        (failed && !being_tried).then_some(item)
    }

    /// A point in time as the principal reads it: `2026-11-04 14:03 (2h05m ago)`, in their time
    /// zone.
    fn when(&self, at_ms: u64) -> String {
        let now_ms = self.snapshot.now_ms;
        let Ok(at) = jiff::Timestamp::from_millisecond(i64::try_from(at_ms).unwrap_or(i64::MAX))
        else {
            return at_ms.to_string();
        };
        let clock = at
            .to_zoned_datetime(self.time_zone.clone())
            .strftime("%Y-%m-%d %H:%M")
            .to_string();
        let relative = match at_ms.cmp(&now_ms) {
            std::cmp::Ordering::Less => {
                format!("{} ago", crate::text::duration(now_ms - at_ms))
            }
            std::cmp::Ordering::Equal => "now".to_owned(),
            std::cmp::Ordering::Greater => {
                format!("in {}", crate::text::duration(at_ms - now_ms))
            }
        };
        format!("{clock} ({relative})")
    }

    fn mention(&self, comment: CommentId) -> Option<&MentionEntry> {
        self.snapshot
            .mentions
            .iter()
            .find(|mention| mention.comment == comment)
    }

    /// What the key that marks read acts on, while the list has the keys and a draft or a mention
    /// is selected on the Now tab: its item, and what is listed of it, whichever of the two is
    /// selected. The mentions are marked up to the newest listed: one written since the snapshot
    /// still waits.
    pub fn selected_unread(&self) -> Option<(ItemId, Unread)> {
        if self.tab != Tab::Now || !self.list_has_keys() {
            return None;
        }
        let item = match self.now.selection.get()? {
            NowRow::Mention(comment) => self.mention(*comment)?.item.id(),
            NowRow::Waiting(key) => self.waiting(key)?.draft()?,
            NowRow::Session(_) | NowRow::Merging(_) | NowRow::Flag(_) => return None,
        };
        let draft_waits = (self.snapshot.waiting.iter())
            .filter_map(InboxEntry::draft)
            .any(|draft| item == draft);
        let newest_mention = (self.snapshot.mentions.iter())
            .rfind(|mention| mention.item.id() == item)
            .map(|mention| mention.comment);
        Some((item, Unread::new(draft_waits, newest_mention)?))
    }

    fn waiting(&self, key: &InboxKey) -> Option<&InboxEntry> {
        self.snapshot
            .waiting
            .iter()
            .find(|entry| &entry.key() == key)
    }

    /// The details opened on the tab on screen, the latest on top.
    pub fn stack(&self) -> &Vec<Opened> {
        match self.tab {
            Tab::Now => &self.now.panes.stack,
            Tab::Items => &self.items.list.panes.stack,
            Tab::Agents => &self.agents.panes.stack,
            Tab::Log => &self.log.stack,
        }
    }

    fn stack_mut(&mut self) -> &mut Vec<Opened> {
        match self.tab {
            Tab::Now => &mut self.now.panes.stack,
            Tab::Items => &mut self.items.list.panes.stack,
            Tab::Agents => &mut self.agents.panes.stack,
            Tab::Log => &mut self.log.stack,
        }
    }

    fn jumped_from_mut(&mut self) -> &mut Vec<Vec<Opened>> {
        match self.tab {
            Tab::Now => &mut self.now.panes.jumped_from,
            Tab::Items => &mut self.items.list.panes.jumped_from,
            Tab::Agents => &mut self.agents.panes.jumped_from,
            Tab::Log => &mut self.log.jumped_from,
        }
    }

    /// The stacks left by following a link on the tab on screen, for `ctrl+o` to go back to.
    pub fn jumped_from(&self) -> &Vec<Vec<Opened>> {
        match self.tab {
            Tab::Now => &self.now.panes.jumped_from,
            Tab::Items => &self.items.list.panes.jumped_from,
            Tab::Agents => &self.agents.panes.jumped_from,
            Tab::Log => &self.log.jumped_from,
        }
    }

    pub fn panes(&self) -> Option<&Panes> {
        match self.tab {
            Tab::Now => Some(&self.now.panes),
            Tab::Items => Some(&self.items.list.panes),
            Tab::Agents => Some(&self.agents.panes),
            Tab::Log => None,
        }
    }

    fn panes_mut(&mut self) -> Option<&mut Panes> {
        match self.tab {
            Tab::Now => Some(&mut self.now.panes),
            Tab::Items => Some(&mut self.items.list.panes),
            Tab::Agents => Some(&mut self.agents.panes),
            Tab::Log => None,
        }
    }

    /// Keeps the scroll of the text on screen and the top of the list to what drawing showed of
    /// them, so that the next key moves them from there rather than from past their end; and
    /// where a click lands.
    pub fn shown(&mut self, drawn: Drawn) {
        self.clickable = drawn.clickable;
        // A selection stays in the detail it was made in, and goes with it.
        let on_screen = self.clickable.text.as_ref().map(|text| &text.detail);
        match &mut self.selection {
            Some(selection) if on_screen == Some(&selection.detail) => {
                selection.text = drawn.selected.unwrap_or_default();
            }
            Some(_) => self.selection = None,
            None => {}
        }
        self.hovered = drawn.hovered;
        self.readable_request = drawn.request;
        if let Some(list_top) = drawn.list_top
            && let Some(panes) = self.panes_mut()
        {
            panes.list_top = panes.list_top.at(list_top);
        }
        if let Some(keys) = drawn.keys
            && let Some(Prompt::Keys { scroll }) = &mut self.prompt
        {
            *scroll = keys;
        }
        for pane in self.diffs.values_mut().chain(self.work_at.values_mut()) {
            pane.area = None;
        }
        for lines in self.transcript_lines.values_mut() {
            lines.hidden();
        }
        match drawn.detail {
            Some(DrawnDetail::Diff { area, top, cursor }) => {
                if let Some(pane) = self.diff_on_top_mut() {
                    pane.shown(area, top, cursor);
                }
            }
            Some(DrawnDetail::Transcript {
                session,
                area,
                scroll,
                cursor,
            }) => {
                if let Some(lines) = self.transcript_lines.get_mut(&session) {
                    lines.shown(area, scroll.top(), cursor);
                }
                if let Some(opened) = self.stack_mut().last_mut() {
                    opened.scroll = scroll;
                }
            }
            Some(DrawnDetail::Text(scroll)) => {
                let is_log = self.tab == Tab::Log;
                match self.stack_mut().last_mut() {
                    Some(opened) => opened.scroll = scroll,
                    None if is_log => self.log.scroll = scroll,
                    None => {}
                }
            }
            None => {}
        }
    }

    /// Whether the keys go to the list of the tab on screen, rather than to a detail opened from
    /// it: when none is, or when the list has taken them back. The log is the list of its tab.
    pub fn list_has_keys(&self) -> bool {
        match self.panes() {
            Some(panes) => panes.stack.is_empty() || panes.keys == Pane::List,
            None => self.log.stack.is_empty(),
        }
    }

    /// The details on the way from the list to what is on screen: those opened, or in a wide
    /// window the selection's. None with only the list on screen, even with details kept.
    pub fn path(&self) -> Vec<Detail> {
        if !self.shows_both() && self.list_has_keys() {
            return Vec::new();
        }
        match self.stack() {
            stack if !stack.is_empty() => {
                stack.iter().map(|opened| opened.detail.clone()).collect()
            }
            _ => self
                .on_screen()
                .map(|opened| opened.detail)
                .into_iter()
                .collect(),
        }
    }

    /// The title of an item, as far as the snapshot knows it.
    pub fn item_title(&self, item: TaskId) -> Option<&str> {
        let snapshot = &self.snapshot;
        let sessions = snapshot
            .working
            .iter()
            .chain(
                snapshot
                    .agents
                    .iter()
                    .flat_map(|agent| agent.sessions.iter()),
            )
            .map(|session| (session.item, session.title.as_str()));
        let waiting = snapshot
            .waiting
            .iter()
            .filter_map(|entry| match entry {
                InboxEntry::Permission { item, .. } => item.as_ref(),
                InboxEntry::Blocker { item, .. }
                | InboxEntry::Review { item, .. }
                | InboxEntry::Notice { item, .. }
                | InboxEntry::AtOrigin { item, .. } => Some(item),
                InboxEntry::Draft { item, .. } => item.task(),
                InboxEntry::MachineFault { .. }
                | InboxEntry::LostPush { .. }
                | InboxEntry::UnrelatedTarget { .. }
                | InboxEntry::MissingTarget { .. }
                | InboxEntry::RewrittenOrigin { .. } => None,
            })
            .chain(
                snapshot
                    .mentions
                    .iter()
                    .filter_map(|mention| mention.item.task()),
            )
            .map(|item| (item.id, item.title.as_str()));
        let listed = snapshot
            .items
            .iter()
            .flat_map(|group| group.items.iter())
            .find(|row| row.id == item)
            .map(|row| row.title.as_str());
        listed.or_else(|| {
            sessions
                .chain(waiting)
                .find(|(known, _)| *known == item)
                .map(|(_, title)| title)
        })
    }

    /// The detail of what is selected on the tab on screen.
    fn selected_detail(&self) -> Option<Detail> {
        match self.tab {
            Tab::Now => self.detail_of(self.now.selection.get()?),
            Tab::Items => Some(match *self.items.list.selection.get()? {
                ItemRow::Task(task) => Detail::Item(task),
                ItemRow::Bundle(bundle) => Detail::Bundle(bundle),
            }),
            Tab::Agents => Some(match self.agents.selection.get()? {
                AgentRow::Agent(agent) => Detail::Agent(agent.clone()),
                AgentRow::Session(session) => Detail::Session(*session),
            }),
            Tab::Log => None,
        }
    }

    /// The detail the keys act on: the one opened last, else the selection's. A session on the
    /// Now tab opens its item, but the keys of its row act on the session.
    fn detail_for_keys(&self) -> Option<Detail> {
        if let Some(session) = self.session_of_now_row() {
            return Some(Detail::Session(session));
        }
        match self.stack().last() {
            Some(opened) => Some(opened.detail.clone()),
            None => self.selected_detail(),
        }
    }

    /// The session of the selected row of the Now tab, while the list has the keys.
    fn session_of_now_row(&self) -> Option<SessionId> {
        if self.tab != Tab::Now || !self.list_has_keys() {
            return None;
        }
        match self.now.selection.get()? {
            NowRow::Session(session) => Some(*session),
            NowRow::Waiting(key) => match self.waiting(key)? {
                InboxEntry::Permission { session, .. } => Some(*session),
                InboxEntry::Blocker { .. }
                | InboxEntry::Review { .. }
                | InboxEntry::Draft { .. }
                | InboxEntry::Notice { .. }
                | InboxEntry::MachineFault { .. }
                | InboxEntry::LostPush { .. }
                | InboxEntry::UnrelatedTarget { .. }
                | InboxEntry::MissingTarget { .. }
                | InboxEntry::RewrittenOrigin { .. }
                | InboxEntry::AtOrigin { .. } => None,
            },
            NowRow::Mention(_) | NowRow::Merging(_) | NowRow::Flag(_) => None,
        }
    }

    /// The detail on screen: the one opened last, or beside the list the selection's. With one
    /// pane on screen, none while the list has the keys.
    pub fn on_screen(&self) -> Option<Opened> {
        if !self.shows_both() && self.list_has_keys() {
            return None;
        }
        if let Some(opened) = self.stack().last() {
            return Some(opened.clone());
        }
        let detail = self.selected_detail()?;
        Some(Opened::new(detail))
    }

    /// What the workspace is asked about, for what is on screen.
    pub fn wanted(&self) -> Wanted {
        Wanted {
            detail: self.on_screen().map(|opened| opened.detail),
            listing: match self.tab {
                Tab::Items => Some(Listing::Items(ItemListing {
                    grouping: self.items.grouping,
                    order: self.items.order,
                    search: self.items_search(),
                })),
                Tab::Agents => Some(Listing::Agents),
                Tab::Now | Tab::Log => None,
            },
        }
    }

    /// What waits that the keys on screen act on: the selected entry, the permission request of
    /// a selected or open session, or what waits about the selected or open item.
    pub fn subjects(&self) -> Vec<&InboxEntry> {
        if self.list_has_keys()
            && self.tab == Tab::Now
            && let Some(NowRow::Waiting(key)) = self.now.selection.get()
        {
            return self.waiting(key).into_iter().collect();
        }
        let waiting = self.snapshot.waiting.iter();
        match self.detail_for_keys() {
            Some(Detail::Session(id)) => waiting
                .filter(
                    |entry| matches!(entry, InboxEntry::Permission { session, .. } if *session == id),
                )
                .collect(),
            Some(Detail::Item(id)) => waiting
                .filter(|entry| match entry {
                    InboxEntry::Blocker { item, .. }
                    | InboxEntry::Review { item, .. }
                    | InboxEntry::AtOrigin { item, .. } => item.id == id,
                    InboxEntry::Permission { item, .. } => {
                        item.as_ref().is_some_and(|item| item.id == id)
                    }
                    InboxEntry::Draft { .. }
                    | InboxEntry::Notice { .. }
                    | InboxEntry::MachineFault { .. }
                    | InboxEntry::LostPush { .. }
                    | InboxEntry::UnrelatedTarget { .. }
                    | InboxEntry::MissingTarget { .. }
                    | InboxEntry::RewrittenOrigin { .. } => false,
                })
                .collect(),
            // A diff is looked at to review it.
            Some(Detail::Diff(id)) => waiting
                .filter(|entry| match entry {
                    InboxEntry::Review { item, .. } => item.id == id,
                    InboxEntry::Permission { .. }
                    | InboxEntry::Blocker { .. }
                    | InboxEntry::Draft { .. }
                    | InboxEntry::Notice { .. }
                    | InboxEntry::MachineFault { .. }
                    | InboxEntry::LostPush { .. }
                    | InboxEntry::UnrelatedTarget { .. }
                    | InboxEntry::MissingTarget { .. }
| InboxEntry::RewrittenOrigin { .. } | InboxEntry::AtOrigin { .. } => false,
                })
                .collect(),
            Some(Detail::Bundle(_) | Detail::Agent(_) | Detail::Flag(_) | Detail::WorkAt { .. })
            | None => Vec::new(),
        }
    }

    /// The item the item keys act on: of the open or selected detail.
    pub fn item_subject(&self) -> Option<TaskId> {
        match self.detail_for_keys()? {
            Detail::Item(item) | Detail::Diff(item) => Some(item),
            Detail::Session(session) => self.session_info(session).map(|info| info.item),
            // The work at a comment is only read.
            Detail::Bundle(_) | Detail::Agent(_) | Detail::Flag(_) | Detail::WorkAt { .. } => None,
        }
    }

    /// The bundle the bundle keys act on: of the open or selected detail.
    pub fn bundle_subject(&self) -> Option<BundleId> {
        match self.detail_for_keys()? {
            Detail::Bundle(bundle) => Some(bundle),
            Detail::Item(_)
            | Detail::Session(_)
            | Detail::Diff(_)
            | Detail::WorkAt { .. }
            | Detail::Agent(_)
            | Detail::Flag(_) => None,
        }
    }

    /// The agent `e` and `E` edit: of the open or selected detail.
    pub fn agent_subject(&self) -> Option<AgentId> {
        match self.detail_for_keys()? {
            Detail::Agent(agent) => Some(agent),
            Detail::Item(_)
            | Detail::Bundle(_)
            | Detail::Session(_)
            | Detail::Diff(_)
            | Detail::WorkAt { .. }
            | Detail::Flag(_) => None,
        }
    }

    /// Edits `agent`, from the text kept for it if there is one.
    pub(super) fn edit_agent(&self, agent: AgentId) -> Effect {
        let kept_from = self.unsent.keys().find_map(|unsent| {
            let Unsent::AgentText { agent: of, opened } = unsent else {
                return None;
            };
            (*of == agent).then(|| opened.clone())
        });
        Effect::EditAgent { agent, kept_from }
    }

    /// The bundle `n` writes a new task in: the one selected on the Items tab, or that of the
    /// task selected under it, while the tab groups by bundle.
    pub fn bundle_of_selection(&self) -> Option<BundleId> {
        if self.tab != Tab::Items {
            return None;
        }
        let selected = *self.items.list.selection.get()?;
        self.item_groups().into_iter().find_map(|group| {
            let Heading::Bundle(bundle) = group.heading else {
                return None;
            };
            let in_group = selected == ItemRow::Bundle(bundle.id)
                || group
                    .tasks
                    .iter()
                    .any(|task| selected == ItemRow::Task(task.id));
            in_group.then_some(bundle.id)
        })
    }

    /// The items the keys that change items act on: those marked, else the one the item keys
    /// act on.
    pub fn items_subject(&self) -> Option<Vec<TaskId>> {
        let marked = self.marked_items();
        if marked.is_empty() {
            self.item_subject().map(|item| vec![item])
        } else {
            Some(marked)
        }
    }

    /// The session `x` stops: the one open, or selected, while it is live.
    pub fn session_subject(&self) -> Option<SessionId> {
        match self.detail_for_keys()? {
            Detail::Session(session) => self
                .session_info(session)
                .filter(|info| match info.status {
                    SessionStatus::Live | SessionStatus::Parked => true,
                    SessionStatus::Ended { .. } => false,
                })
                .map(|info| info.id),
            Detail::Item(_)
            | Detail::Bundle(_)
            | Detail::Agent(_)
            | Detail::Flag(_)
            | Detail::Diff(_)
            | Detail::WorkAt { .. } => None,
        }
    }

    /// What the snapshot knows of a session: as one that works, one in view, or one of an agent.
    pub fn session_info(&self, session: SessionId) -> Option<&SessionInfo> {
        let in_view = match &self.snapshot.in_view {
            Some(InView::Session { info, .. }) => Some(&**info),
            Some(
                InView::Item { .. }
                | InView::Bundle { .. }
                | InView::Agent { .. }
                | InView::Flag { .. }
                | InView::Diff { .. }
                | InView::WorkAt { .. },
            )
            | None => None,
        };
        self.snapshot
            .working
            .iter()
            .chain(in_view)
            .chain(
                self.snapshot
                    .agents
                    .iter()
                    .flat_map(|agent| agent.sessions.iter()),
            )
            .find(|info| info.id == session)
    }

    /// Opens where `request` can be read: its item, from the top, or its session without one.
    fn open_request(&mut self, request: Request) {
        let Some(detail) = self
            .snapshot
            .waiting
            .iter()
            .find(|entry| entry.request() == Some(request))
            .and_then(|entry| self.detail_of(&NowRow::Waiting(entry.key())))
        else {
            return;
        };
        if self.detail_for_keys().as_ref() == Some(&detail) {
            self.status = Some(Status::ActionFailed {
                error: "read the request to its end, then answer it".to_owned(),
                at_ms: self.snapshot.now_ms,
            });
        }
        self.open(detail.clone());
        if let Some(opened) = self.stack_mut().last_mut()
            && opened.detail == detail
        {
            opened.scroll = detail.start();
        }
    }

    /// The item whose work `D` shows: of a review waiting, or of the item keys.
    fn item_with_work(&self) -> Option<TaskId> {
        let review = self
            .subjects()
            .into_iter()
            .find_map(|entry| entry.review().map(|(item, _)| item));
        review.or_else(|| self.item_subject())
    }

    /// Opens `detail`: on top of the one with the keys, or from the list in place of those
    /// opened before. Those opened from the list on `detail` before are given the keys back as
    /// they were left.
    fn open(&mut self, detail: Detail) {
        self.opening(&detail);
        let from_list = self.list_has_keys();
        if let Some(panes) = self.panes_mut() {
            panes.keys = Pane::Detail;
        }
        let stack = self.stack_mut();
        if from_list {
            if stack.first().is_some_and(|opened| opened.detail == detail) {
                return;
            }
            stack.clear();
            self.jumped_from_mut().clear();
        } else if stack.last().is_some_and(|opened| opened.detail == detail) {
            return;
        }
        self.push(detail);
    }

    /// Follows a link to `detail`: from the list as `open` does; from a detail, in place of the
    /// stack, which `ctrl+o` goes back to, so the breadcrumb shows only the way along `l`.
    fn open_link(&mut self, detail: Detail) {
        if self.list_has_keys() {
            self.open(detail);
            return;
        }
        if self
            .stack()
            .last()
            .is_some_and(|opened| opened.detail == detail)
        {
            return;
        }
        self.opening(&detail);
        let left = std::mem::take(self.stack_mut());
        self.jumped_from_mut().push(left);
        self.push(detail);
    }

    /// `ctrl+o`: back to the stack left by the latest link followed, with the keys.
    fn jump_back(&mut self) {
        let Some(stack) = self.jumped_from_mut().pop() else {
            return;
        };
        *self.stack_mut() = stack;
        if let Some(panes) = self.panes_mut() {
            panes.keys = Pane::Detail;
        }
    }

    /// An item opened is warned of no more; a diff opened keeps its cursor and comments.
    fn opening(&mut self, detail: &Detail) {
        if let Detail::Item(item) = detail {
            self.moved_back.retain(|moved| moved.item != *item);
        }
        match detail {
            Detail::Diff(item) => {
                self.diffs.entry(*item).or_default();
            }
            Detail::WorkAt { item, comment } => {
                self.work_at.entry((*item, *comment)).or_default();
            }
            Detail::Item(_)
            | Detail::Bundle(_)
            | Detail::Session(_)
            | Detail::Agent(_)
            | Detail::Flag(_) => {}
        }
    }

    /// Puts `detail` on top of the stack.
    fn push(&mut self, detail: Detail) {
        self.stack_mut().push(Opened::new(detail));
    }

    /// `i` in a diff or session of `item`: the item stands left of it, so back to the nearest
    /// `item` lower on the stack (as `h` would, keeping its scroll), else the item in place of
    /// the diff or session.
    fn open_item_of_top(&mut self, item: TaskId) {
        let stack = self.stack_mut();
        let lower = stack.len().saturating_sub(1);
        if let Some(index) = stack[..lower]
            .iter()
            .rposition(|opened| opened.detail == Detail::Item(item))
        {
            stack.truncate(index + 1);
            return;
        }
        stack.pop();
        let detail = Detail::Item(item);
        self.opening(&detail);
        self.push(detail);
    }

    /// What the snapshot has read for `detail`; nothing while it still shows another detail.
    pub fn in_view_of(&self, detail: &Detail) -> Option<&InView> {
        self.snapshot
            .in_view
            .as_ref()
            .filter(|in_view| in_view.is_of(detail))
    }

    /// The diff open on top, on screen or kept beside the list: of an item's work, or of the work
    /// at a comment.
    pub fn diff_on_top(&self) -> Option<&DiffPane> {
        match self.stack().last()?.detail {
            Detail::Diff(item) => self.diffs.get(&item),
            Detail::WorkAt { item, comment } => self.work_at.get(&(item, comment)),
            Detail::Item(_)
            | Detail::Bundle(_)
            | Detail::Session(_)
            | Detail::Agent(_)
            | Detail::Flag(_) => None,
        }
    }

    /// The diff open on top, on screen or kept beside the list.
    pub fn diff_on_top_mut(&mut self) -> Option<&mut DiffPane> {
        match self.stack().last()?.detail {
            Detail::Diff(item) => self.diffs.get_mut(&item),
            Detail::WorkAt { item, comment } => self.work_at.get_mut(&(item, comment)),
            Detail::Item(_)
            | Detail::Bundle(_)
            | Detail::Session(_)
            | Detail::Agent(_)
            | Detail::Flag(_) => None,
        }
    }

    /// Whether the work of `item` waits for the principal's review.
    fn review_waits(&self, item: TaskId) -> bool {
        self.snapshot
            .waiting
            .iter()
            .any(|entry| entry.review_of(item).is_some())
    }

    /// The commit of `item` the principal looks at when giving a verdict: the one the diff on
    /// screen shows (none for work without commits), or without a diff read, the one the review
    /// waiting in the inbox is of.
    fn reviewed_commit(&self, item: TaskId) -> Option<CommitId> {
        let shown = self.diffs.get(&item).and_then(|pane| match pane.work() {
            Some(Ok(work)) => Some(match work.changes {
                Changes::NoCommits => None,
                Changes::Files(_) => Some(work.commit),
            }),
            Some(Err(_)) | None => None,
        });
        shown.unwrap_or_else(|| {
            self.snapshot
                .waiting
                .iter()
                .find_map(|entry| entry.review_of(item))
                .flatten()
        })
    }

    /// The comments on lines of the review of `item` being written.
    pub fn drafts(&self, item: TaskId) -> &[LineComment] {
        self.diffs.get(&item).map_or(&[], |pane| pane.drafts())
    }

    /// What is written and not sent, which quitting drops: `2 drafts of the review of #k3f7ab and
    /// 1 text`. None when there is nothing.
    pub fn unsent_work(&self) -> Option<String> {
        let mut parts = Vec::new();
        let reviews: Vec<(TaskId, usize)> = self
            .diffs
            .iter()
            .map(|(item, pane)| (*item, pane.drafts().len()))
            .filter(|(_, drafts)| *drafts > 0)
            .collect();
        let drafts = drafts_label(reviews.iter().map(|(_, drafts)| drafts).sum());
        match reviews[..] {
            [] => {}
            [(item, _)] => parts.push(format!("{drafts} of the review of #{}", item.short())),
            _ => parts.push(format!("{drafts} of {} reviews", reviews.len())),
        }
        let typing = self.prompt.as_ref().and_then(Prompt::typed).is_some();
        match self.unsent.len() + usize::from(typing) {
            0 => {}
            1 => parts.push("1 text".to_owned()),
            texts => parts.push(format!("{texts} texts")),
        }
        (!parts.is_empty()).then(|| parts.join(" and "))
    }

    /// Takes in a comment on lines written in `$EDITOR`: a draft of the review of `item`, in
    /// place of `replacing`.
    pub fn drafted(&mut self, item: TaskId, comment: LineComment, replacing: Option<usize>) {
        if let Some(pane) = self.diffs.get_mut(&item) {
            pane.drafted(comment, replacing);
        }
    }

    /// The review of `item` was sent, with its drafts.
    pub fn reviewed(&mut self, item: TaskId) {
        if let Some(pane) = self.diffs.get_mut(&item) {
            pane.clear_drafts();
        }
    }

    /// The first `posted` drafts of the review of `item` were posted, but the verdict was not
    /// given: they are not drafts any more, and the rest still are.
    pub fn drafts_posted(&mut self, item: TaskId, posted: usize) {
        if let Some(pane) = self.diffs.get_mut(&item) {
            pane.drop_first_drafts(posted);
        }
    }

    /// Whether the keys go to a diff.
    pub fn diff_has_keys(&self) -> bool {
        !self.list_has_keys()
            && matches!(
                self.stack().last(),
                Some(Opened {
                    detail: Detail::Diff(_) | Detail::WorkAt { .. },
                    ..
                })
            )
    }
}
