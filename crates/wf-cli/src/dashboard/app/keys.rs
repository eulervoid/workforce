//! What keys do, outside a prompt.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tui_input::Input;
use wf_core::event::CommentKind;
use wf_core::id::{BundleId, SessionId, TaskId};
use wf_harness::Permission;

use super::clickable::Request;
use super::effect::{Effect, TaskChange};
use super::nav::{Navigated, NowRow, Opened, Pane, Scroll, Sideways};
use super::prompt::{BundleField, Field, Filtered, Prompt, Written};
use super::{App, Extending, GROUPINGS, ItemRow, ORDERS, Split, Status, Tab, bundle_titles_fit};
use crate::cli::TaskGrouping;
use crate::dashboard::snapshot::{Detail, InView, InboxKey};
use crate::dashboard::transcript_lines::TranscriptLines;
use crate::transcript::Verbosity;

/// What the keys that act on what waits made of a key.
pub(super) enum Acted {
    /// It asks this of the workforce.
    Effect(Effect),
    /// It did something to the dashboard itself: opened a prompt or a detail.
    Handled,
    /// It is not one of those keys, or there is nothing for it to act on: the keys of the
    /// screen are tried next.
    Unhandled,
}

impl From<Option<Effect>> for Acted {
    fn from(effect: Option<Effect>) -> Self {
        effect.map_or(Acted::Unhandled, Acted::Effect)
    }
}

/// What a key that acts on one item does, as it is refused while items are marked: `e edits one
/// item`. `None` for another key.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "crossterm's `KeyCode` has keys no binding uses"
)]
fn one_task_key(code: KeyCode) -> Option<&'static str> {
    Some(match code {
        KeyCode::Char('e') => "e edits one item",
        KeyCode::Char('c') => "c comments on one item",
        KeyCode::Char('s') => "s starts one item",
        KeyCode::Char('w') => "w shows the work of one item",
        KeyCode::Char('D') => "D shows the diff of one item",
        KeyCode::Char('r') => "r answers a blocker of one item",
        KeyCode::Char('R') => "R answers a blocker of one item in $EDITOR",
        KeyCode::Char('v') => "v reviews one item",
        KeyCode::Char('t') => "t tries the merge of one item",
        KeyCode::Char('x') => "x stops the session of one item",
        _ => return None,
    })
}

/// Whether `key` is pressed with a modifier other than shift, such as ctrl or alt: another key than
/// the one without it.
fn is_chord(key: KeyEvent) -> bool {
    !key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
}

/// Which way a key that extends the marks moves the cursor: `J`/`K` and shift ↓/↑.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "crossterm's `KeyCode` has keys no binding uses"
)]
fn extends_marks(key: KeyEvent) -> Option<KeyCode> {
    let shifted = key.modifiers.contains(KeyModifiers::SHIFT);
    match key.code {
        KeyCode::Char('J') => Some(KeyCode::Down),
        KeyCode::Char('K') => Some(KeyCode::Up),
        KeyCode::Down | KeyCode::Up if shifted => Some(key.code),
        _ => None,
    }
}

impl App {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub fn key(&mut self, key: KeyEvent) -> Option<Effect> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            // What was being typed is kept, as with esc, in case the principal goes on after all.
            if let Some(prompt) = self.prompt.take_if(|prompt| prompt.typed().is_some()) {
                self.prompt_key(prompt, KeyEvent::from(KeyCode::Esc));
            }
            return self.quit();
        }
        if is_chord(key) && !self.is_bound_chord(key) {
            return None;
        }
        self.unconfirmed_allow = None;
        self.moved_back.clear();
        if extends_marks(key).is_none() {
            self.items.extending = None;
        }
        if matches!(
            self.status,
            Some(
                Status::Done { .. } | Status::ActionFailed { .. } | Status::TranscriptFailed { .. }
            )
        ) {
            self.status = None;
        }
        if let Some(prompt) = self.prompt.take() {
            let (prompt, effect) = self.prompt_key(prompt, key);
            self.prompt = prompt;
            return effect;
        }
        if key.code == KeyCode::Esc && self.selection.take().is_some() {
            return None;
        }
        // In a diff, `v` selects lines, as in vim, and `R` asks for the verdict; `c` and `r`
        // write about the lines; `e` and `d` edit and drop a draft of the review; `p` pages it.
        if matches!(key.code, KeyCode::Char('v' | 'c' | 'r' | 'e' | 'd' | 'p'))
            && self.diff_has_keys()
        {
            return self.detail_key(key);
        }
        match self.act(key) {
            Acted::Effect(effect) => return Some(effect),
            Acted::Handled => return None,
            Acted::Unhandled => {}
        }
        match key.code {
            KeyCode::Char('o') if is_chord(key) => self.jump_back(),
            KeyCode::Char('h') if is_chord(key) => self.scroll_first_table(Sideways::Left),
            KeyCode::Char('l') if is_chord(key) => self.scroll_first_table(Sideways::Right),
            KeyCode::Char('q') => return self.quit(),
            // In a transcript, `n` goes to the next session.
            KeyCode::Char('n') if self.list_has_keys() => {
                return Some(match self.tab {
                    Tab::Agents => Effect::AddAgent,
                    Tab::Now | Tab::Tasks | Tab::Log => Effect::AddTask {
                        bundle: self.bundle_of_selection(),
                    },
                });
            }
            KeyCode::Char('?') => {
                self.prompt = Some(Prompt::Keys {
                    scroll: Scroll::At(0),
                });
            }
            KeyCode::Char('1') => self.tab = Tab::Now,
            KeyCode::Char('2') => self.tab = Tab::Tasks,
            KeyCode::Char('3') => self.tab = Tab::Agents,
            KeyCode::Char('4') => self.tab = Tab::Log,
            KeyCode::Tab => self.tab = self.tab.next(),
            KeyCode::BackTab => self.tab = self.tab.previous(),
            KeyCode::Char('H') => self.step_split(Pane::List),
            KeyCode::Char('L') => self.step_split(Pane::Detail),
            KeyCode::Left if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.step_split(Pane::List);
            }
            KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.step_split(Pane::Detail);
            }
            // A detail covers the list behind it, so the list takes no keys while one is open.
            _ if !self.list_has_keys() => return self.detail_key(key),
            _ if self.tab == Tab::Log => self.log_key(key),
            _ if self.tab == Tab::Tasks && self.mark_key(key) => {}
            _ if self.move_selection(key) => {}
            _ => self.list_key(key),
        }
        None
    }

    /// Quits, but asks first while there are drafts or texts that would go with it. Asked for again
    /// with `ctrl+c`, it quits.
    fn quit(&mut self) -> Option<Effect> {
        if self.unsent_work().is_none() || matches!(self.prompt, Some(Prompt::Quit)) {
            return Some(Effect::Quit);
        }
        self.prompt = Some(Prompt::Quit);
        None
    }

    /// Whether a chord does something here: `ctrl+o` goes back from a link, `ctrl+h` and `ctrl+l`
    /// scroll a table sideways, and a text being typed takes those that edit it, and `ctrl+g`.
    /// `ctrl+c` quits wherever it is pressed.
    fn is_bound_chord(&self, key: KeyEvent) -> bool {
        match &self.prompt {
            None => {
                matches!(key.code, KeyCode::Char('o' | 'h' | 'l'))
                    && key.modifiers == KeyModifiers::CONTROL
            }
            Some(
                Prompt::Filter { .. }
                | Prompt::Answer { .. }
                | Prompt::Comment { .. }
                | Prompt::LineComment { .. }
                | Prompt::Set(_)
                | Prompt::Model(_),
            ) => !matches!(
                key.code,
                KeyCode::Enter | KeyCode::Esc | KeyCode::Up | KeyCode::Down
            ),
            Some(
                Prompt::Verdict { .. }
                | Prompt::Choose(_)
                | Prompt::Stop { .. }
                | Prompt::Quit
                | Prompt::Keys { .. },
            ) => false,
        }
    }

    /// `H` or `L`: one step of a wide window from the split towards the whole window for
    /// `towards`, or back. `list only ←H— split —L→ detail only`
    pub(super) fn step_split(&mut self, towards: Pane) {
        if !self.is_wide() || self.panes().is_none() {
            return;
        }
        match self.split {
            Split::Both => {
                match towards {
                    Pane::List => self.keys_to_list(),
                    Pane::Detail => self.keys_to_detail(),
                }
                // Without a detail to give the keys to, both stay.
                if self.pane_with_keys() == towards {
                    self.split = Split::One;
                }
            }
            Split::One if self.pane_with_keys() != towards => self.split = Split::Both,
            Split::One => {}
        }
    }

    pub(super) fn pane_with_keys(&self) -> Pane {
        if self.list_has_keys() {
            Pane::List
        } else {
            Pane::Detail
        }
    }

    /// The keys that act on what waits, on items and on sessions, for whatever is on screen.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub(super) fn act(&mut self, key: KeyEvent) -> Acted {
        if let Some(what) = one_task_key(key.code)
            && !self.marked_tasks().is_empty()
        {
            self.status = Some(Status::ActionFailed {
                error: format!("{what}; esc clears the marks"),
                at_ms: self.snapshot.now_ms,
            });
            return Acted::Handled;
        }
        // On the selected draft or mention, whether its item is a task or a bundle.
        if key.code == KeyCode::Char('M') {
            return Acted::from(
                self.selected_unread()
                    .map(|(item, unread)| Effect::MarkRead { item, unread }),
            );
        }
        if self.marked_tasks().is_empty()
            && let Some(bundle) = self.bundle_subject()
        {
            return self.bundle_key(bundle, key);
        }
        let subjects = self.subjects();
        let permission = subjects.iter().find_map(|entry| entry.request());
        let blocker = subjects.iter().find_map(|entry| entry.blocker());
        let review = subjects
            .iter()
            .find_map(|entry| entry.review().map(|(item, _)| item));
        match key.code {
            KeyCode::Char('a') => match permission {
                Some(request) => self.answer(request, Permission::Allow),
                None => Acted::Unhandled,
            },
            KeyCode::Char('d') => match permission {
                Some(request) => self.answer(request, Permission::Deny),
                None => Acted::Unhandled,
            },
            KeyCode::Char('r') => {
                let Some((item, blocker)) = blocker else {
                    return Acted::Unhandled;
                };
                self.prompt = Some(Prompt::Answer {
                    item,
                    blocker,
                    input: Input::default(),
                });
                Acted::Handled
            }
            KeyCode::Char('R') => {
                Acted::from(blocker.map(|(item, blocker)| Effect::ResolveInEditor {
                    item,
                    blocker,
                    text: String::new(),
                }))
            }
            KeyCode::Char('v') => {
                let Some(item) = review else {
                    return Acted::Unhandled;
                };
                self.prompt = Some(Prompt::Verdict { item });
                Acted::Handled
            }
            KeyCode::Char('D') => {
                let Some(item) = self.task_with_work() else {
                    return Acted::Unhandled;
                };
                self.open(Detail::Diff(item));
                Acted::Handled
            }
            KeyCode::Char('s') => {
                Acted::from(self.task_subject().map(|item| Effect::ChooseStart { item }))
            }
            KeyCode::Char('w') => Acted::from(
                self.task_subject()
                    .map(|item| Effect::ChooseWorkAt { item }),
            ),
            KeyCode::Char('e') => Acted::from(match self.agent_subject() {
                Some(agent) => Some(Effect::EditAgent { agent }),
                None => self.task_subject().map(|item| Effect::Edit {
                    items: vec![item],
                    field: Field::Text,
                }),
            }),
            KeyCode::Char(key @ ('m' | 'p')) => {
                let field = if key == 'm' {
                    Field::State
                } else {
                    Field::Priority
                };
                Acted::from(
                    self.tasks_subject()
                        .map(|items| Effect::Edit { items, field }),
                )
            }
            KeyCode::Char('E') => Acted::from(match self.agent_subject() {
                Some(agent) => Some(Effect::ChooseAgentField { agent }),
                None => (self.tasks_subject()).map(|items| Effect::ChooseField { items }),
            }),
            KeyCode::Char('A') => Acted::from(self.tasks_subject().map(|items| Effect::Change {
                items,
                change: TaskChange::Archive,
            })),
            KeyCode::Char('c') => {
                let Some(item) = self.task_subject() else {
                    return Acted::Unhandled;
                };
                self.prompt = Some(Prompt::Comment {
                    item: item.into(),
                    input: Input::default(),
                });
                Acted::Handled
            }
            KeyCode::Char('b') => {
                Acted::from(self.pull_request().map(|url| Effect::OpenPullRequest {
                    url: url.to_owned(),
                }))
            }
            KeyCode::Char('t') => {
                Acted::from(self.failed_merge().map(|item| Effect::RetryMerge { item }))
            }
            KeyCode::Char('x') => {
                let Some(session) = self.session_subject() else {
                    return Acted::Unhandled;
                };
                self.prompt = Some(Prompt::Stop {
                    session,
                    input: Input::default(),
                });
                Acted::Handled
            }
            _ => Acted::Unhandled,
        }
    }

    /// Answers `request` when its text is on screen to its end; otherwise opens it, to be answered
    /// from there. Its row on the Now tab, which may cut the command short, is enough to deny it.
    fn answer(&mut self, request: Request, answer: Permission) -> Acted {
        let on_its_row = self.tab == Tab::Now
            && self.list_has_keys()
            && self.now.selection.get()
                == Some(&NowRow::Waiting(InboxKey::Permission {
                    session: request.session,
                    since_ms: request.since_ms,
                }));
        let row_is_enough = match answer {
            Permission::Allow => false,
            Permission::Deny => on_its_row,
        };
        if row_is_enough || self.readable_request == Some(request) {
            return Acted::Effect(Effect::Permit { request, answer });
        }
        self.open_request(request);
        Acted::Handled
    }

    /// The keys that act on a bundle: `m` moves it, `p` sets its priority, `e` edits its title
    /// and body, `E` opens its edit menu, `c` comments on it and `A` archives it.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    fn bundle_key(&mut self, bundle: BundleId, key: KeyEvent) -> Acted {
        let edit = |field| Acted::Effect(Effect::EditBundle { bundle, field });
        match key.code {
            KeyCode::Char('m') => edit(BundleField::State),
            KeyCode::Char('p') => edit(BundleField::Priority),
            KeyCode::Char('e') => edit(BundleField::Text),
            KeyCode::Char('E') => Acted::Effect(Effect::ChooseBundleField { bundle }),
            KeyCode::Char('A') => Acted::Effect(Effect::ArchiveBundle { bundle }),
            KeyCode::Char('c') => {
                self.prompt = Some(Prompt::Comment {
                    item: bundle.into(),
                    input: Input::default(),
                });
                Acted::Handled
            }
            _ => Acted::Unhandled,
        }
    }

    /// The keys of the open detail.
    pub(super) fn detail_key(&mut self, key: KeyEvent) -> Option<Effect> {
        let (task_session, successor) = match self
            .stack()
            .last()
            .and_then(|opened| self.in_view_of(&opened.detail))
        {
            Some(InView::Task { session, .. }) => (*session, None),
            Some(InView::Session { successor, .. }) => {
                (None, successor.as_ref().map(|successor| successor.id))
            }
            Some(
                InView::Bundle { .. }
                | InView::Agent { .. }
                | InView::Flag { .. }
                | InView::Diff { .. }
                | InView::WorkAt { .. },
            )
            | None => (None, None),
        };
        let item_of_session = self.task_subject();
        let page = self.page();
        // A selection in a diff ends before esc goes back.
        if key.code == KeyCode::Esc
            && let Some(pane) = self.diff_on_top_mut()
            && pane.selection.is_some()
        {
            pane.selection = None;
            return None;
        }
        if matches!(key.code, KeyCode::Esc | KeyCode::Left | KeyCode::Char('h')) {
            match self.panes_mut() {
                // The detail opened from the list stays as it is, to come back to with `l`.
                Some(panes) if panes.stack.len() == 1 => panes.keys = Pane::List,
                Some(_) | None => {
                    self.stack_mut().pop();
                }
            }
            return None;
        }
        if let Some(Opened {
            detail: Detail::Diff(item),
            ..
        }) = self.stack().last()
        {
            let item = *item;
            return self.diff_key(item, key);
        }
        // The work at a comment is only read: the keys move in it and fold its files.
        if let Some(Opened {
            detail: Detail::WorkAt { .. },
            ..
        }) = self.stack().last()
        {
            if let Some(pane) = self.diff_on_top_mut() {
                pane.key(key, page);
            }
            return None;
        }
        // The keys that scroll a text move the cursor of a transcript.
        if let Some(Opened {
            detail: Detail::Session(session),
            scroll,
            ..
        }) = self.stack().last().cloned()
            && let Some(lines) = self.transcript_lines.get_mut(&session)
            && let Some(scroll) = lines.key(key, scroll, page)
        {
            if let Some(opened) = self.stack_mut().last_mut() {
                opened.scroll = scroll;
            }
            return None;
        }
        let opened = self.stack_mut().last_mut()?;
        if let Some(scroll) = opened.scroll.key(key, page) {
            opened.scroll = scroll;
            return None;
        }
        match (key.code, &opened.detail) {
            // Item, transcript, diff: each further right.
            (KeyCode::Enter | KeyCode::Right | KeyCode::Char('l'), Detail::Task(item)) => {
                let item = *item;
                match task_session {
                    Some(session) => self.open(Detail::Session(session)),
                    None => self.open(Detail::Diff(item)),
                }
            }
            (KeyCode::Enter, Detail::Session(session)) => {
                let session = *session;
                if let Some(block) = self
                    .transcript_lines
                    .get(&session)
                    .and_then(TranscriptLines::cursor_block)
                {
                    self.toggle_entry(session, block);
                }
            }
            (KeyCode::Right | KeyCode::Char('l'), Detail::Session(_)) => {
                if let Some(item) = item_of_session {
                    self.open(Detail::Diff(item));
                }
            }
            (KeyCode::Char('i'), Detail::Session(_)) => {
                if let Some(item) = item_of_session {
                    self.open_task_of_top(item);
                }
            }
            // The session that ended gives way to the one its item went on in.
            (KeyCode::Char('n'), Detail::Session(_)) => {
                if let Some(successor) = successor {
                    self.stack_mut().pop();
                    self.push(Detail::Session(successor));
                }
            }
            (KeyCode::Char('f'), Detail::Session(_)) => {
                // A line of one transcript is no place in the other: start again at the end.
                opened.scroll = Scroll::END;
                self.verbosity = match self.verbosity {
                    Verbosity::Abridged => Verbosity::Full,
                    Verbosity::Full => Verbosity::Abridged,
                };
                // Every entry, of every transcript, whatever was opened or closed by hand.
                for lines in self.transcript_lines.values_mut() {
                    lines.set_all();
                }
            }
            _ => {}
        }
        None
    }

    /// Opens the entry of the block at `block` of the transcript of `session` in full, or closes
    /// it back to abridged; its first line comes on screen.
    pub(super) fn toggle_entry(&mut self, session: SessionId, block: usize) {
        let (Some(lines), Some(transcript)) = (
            self.transcript_lines.get_mut(&session),
            self.transcripts.get(&session),
        ) else {
            return;
        };
        let Some(first_line) = lines.toggle(block, transcript) else {
            return;
        };
        if let Some(opened) = self.stack_mut().last_mut()
            && opened.detail == Detail::Session(session)
        {
            opened.scroll = Scroll::At(opened.scroll.top().min(first_line));
        }
    }

    /// The keys of the diff of `item`, open on top.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub(super) fn diff_key(&mut self, item: TaskId, key: KeyEvent) -> Option<Effect> {
        let page = self.page();
        match key.code {
            KeyCode::Char('i') => self.open_task_of_top(item),
            KeyCode::Char('R') => {
                if self.review_waits(item) {
                    self.prompt = Some(Prompt::Verdict { item });
                }
            }
            KeyCode::Char('p') => return Some(Effect::PageDiff { item }),
            KeyCode::Char(key @ ('c' | 'r')) => {
                let kind = if key == 'c' {
                    CommentKind::Plain
                } else {
                    CommentKind::ChangeRequest
                };
                // While a review waits, a comment is a draft of it; else it is posted at once.
                let then = if self.review_waits(item) {
                    Written::Draft { replacing: None }
                } else {
                    Written::Post
                };
                let lines = self.diffs.get(&item)?.selected_lines()?;
                self.prompt = Some(Prompt::LineComment {
                    item,
                    kind,
                    lines,
                    then,
                    input: Input::default(),
                });
            }
            KeyCode::Char('e') => {
                let pane = self.diffs.get(&item)?;
                let index = pane.draft_at_cursor()?;
                let draft = pane.drafts()[index].clone();
                self.prompt = Some(Prompt::LineComment {
                    item,
                    kind: draft.kind,
                    lines: draft.lines,
                    then: Written::Draft {
                        replacing: Some(index),
                    },
                    input: Input::new(draft.text),
                });
            }
            KeyCode::Char('d') => {
                let pane = self.diffs.get_mut(&item)?;
                let index = pane.draft_at_cursor()?;
                pane.drop_draft(index);
            }
            _ => {
                if let Some(pane) = self.diffs.get_mut(&item) {
                    pane.key(key, page);
                }
            }
        }
        None
    }

    /// Moves the selection of the list on screen as `key` asks; `false` for a key that is not
    /// one of navigation. The details opened before give way to the selection's, but only when it
    /// moved.
    pub(super) fn move_selection(&mut self, key: KeyEvent) -> bool {
        let page = self.page();
        let navigated = match self.tab {
            Tab::Now => {
                let rows = self.now_rows();
                self.now.selection.key(&rows, key, page)
            }
            Tab::Tasks => {
                let rows = self.item_rows();
                self.items.list.selection.key(&rows, key, page)
            }
            Tab::Agents => {
                let rows = self.agent_rows();
                self.agents.selection.key(&rows, key, page)
            }
            Tab::Log => Navigated::Unused,
        };
        if navigated == Navigated::Moved {
            self.stack_mut().clear();
            self.jumped_from_mut().clear();
            // A list scrolled away from the selection comes back to show it.
            if let Some(panes) = self.panes_mut() {
                panes.list_top = panes.list_top.follow();
            }
        }
        navigated != Navigated::Unused
    }

    /// The keys that mark items on the Tasks tab: space marks or unmarks the item under the
    /// cursor, `J`/`K` and shift ↓/↑ mark the items from where they started to the cursor, and esc
    /// unmarks them all. `false` for another key.
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub(super) fn mark_key(&mut self, key: KeyEvent) -> bool {
        if let Some(towards) = extends_marks(key) {
            self.extend_marks(towards);
            return true;
        }
        match key.code {
            KeyCode::Char(' ') => {
                if let Some(ItemRow::Task(task)) = self.row_under_cursor()
                    && !self.items.marked.remove(&task)
                {
                    self.items.marked.insert(task);
                }
            }
            KeyCode::Esc if !self.items.marked.is_empty() => self.items.marked.clear(),
            _ => return false,
        }
        true
    }

    /// Moves the cursor one row `towards` and marks the tasks from where the run started to it,
    /// besides those marked before the run; the run starts at the cursor when none goes on, or its
    /// row is no longer listed. A bundle's row is passed over, its tasks are not.
    fn extend_marks(&mut self, towards: KeyCode) {
        let Some(start) = self.row_under_cursor() else {
            return;
        };
        let rows = self.item_rows();
        let extending = match self.items.extending.take() {
            Some(extending) if rows.contains(&extending.anchor) => extending,
            Some(_) | None => Extending {
                anchor: start,
                before: self.items.marked.clone(),
            },
        };
        self.move_selection(KeyEvent::from(towards));
        let (Some(anchor), Some(cursor)) = (
            rows.iter().position(|row| *row == extending.anchor),
            self.row_under_cursor()
                .and_then(|cursor| rows.iter().position(|row| *row == cursor)),
        ) else {
            return;
        };
        let range = &rows[anchor.min(cursor)..=anchor.max(cursor)];
        self.items.marked = extending.before.clone();
        self.items
            .marked
            .extend(range.iter().copied().filter_map(ItemRow::task));
        self.items.extending = Some(extending);
    }

    /// The row the cursor of the Tasks tab is on, kept to the rows listed.
    fn row_under_cursor(&mut self) -> Option<ItemRow> {
        let rows = self.item_rows();
        self.items.list.selection.update(&rows);
        self.items.list.selection.get().copied()
    }

    /// The keys of the list on screen, besides those that move its selection.
    pub(super) fn list_key(&mut self, key: KeyEvent) {
        match (self.tab, key.code) {
            (
                Tab::Now | Tab::Tasks | Tab::Agents,
                KeyCode::Enter | KeyCode::Right | KeyCode::Char('l'),
            ) => {
                if let Some(detail) = self.selected_detail() {
                    self.open(detail);
                }
            }
            (Tab::Tasks, KeyCode::Char('o')) => {
                let index = GROUPINGS
                    .iter()
                    .position(|grouping| *grouping == self.items.grouping)
                    .map_or(0, |index| (index + 1) % GROUPINGS.len());
                self.items.grouping = GROUPINGS[index];
            }
            (Tab::Tasks, KeyCode::Char('O')) => {
                let index = ORDERS
                    .iter()
                    .position(|order| *order == self.items.order)
                    .map_or(0, |index| (index + 1) % ORDERS.len());
                self.items.order = ORDERS[index];
            }
            (Tab::Tasks, KeyCode::Char('F')) => {
                self.items.readiness = self.items.readiness.next();
                let rows = self.item_rows();
                self.keep_marks(&rows);
            }
            // Grouped by bundle, the rows say it already: nothing would change on screen.
            (Tab::Tasks, KeyCode::Char('B')) if self.items.grouping != TaskGrouping::Bundle => {
                let titles_fit = bundle_titles_fit(self.shown_list_width());
                self.items.bundles = self.items.bundles.next(titles_fit);
            }
            (Tab::Tasks, KeyCode::Char('.')) => {
                self.items.finished = self.items.finished.toggled();
                let rows = self.item_rows();
                self.keep_marks(&rows);
            }
            (Tab::Tasks, KeyCode::Char('/')) => {
                self.prompt = Some(Prompt::Filter {
                    list: Filtered::Tasks,
                    input: Input::new(self.items.filter.clone()),
                });
            }
            (Tab::Tasks, KeyCode::Esc) => self.items.filter.clear(),
            (Tab::Now | Tab::Tasks | Tab::Agents | Tab::Log, _) => {}
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "crossterm's `KeyCode` has keys no binding uses"
    )]
    pub(super) fn log_key(&mut self, key: KeyEvent) {
        if let Some(scroll) = self.log.scroll.key(key, self.page()) {
            self.log.scroll = scroll;
            return;
        }
        match key.code {
            KeyCode::Char('/') => {
                self.prompt = Some(Prompt::Filter {
                    list: Filtered::Log,
                    input: Input::new(self.log.filter.clone()),
                });
            }
            KeyCode::Esc => {
                self.log.filter.clear();
                self.log.scroll = Scroll::END;
            }
            _ => {}
        }
    }
}
