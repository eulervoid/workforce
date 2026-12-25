//! What the mouse does: the wheel, clicks, moves and drags.

use ratatui::crossterm::event::KeyEvent;
use ratatui::layout::Position;
use wf_harness::Permission;

use super::clickable::{
    CONFIRM_LASTS_MS, DrawnOptions, DrawnTable, Hovered, LeftButton, Request, Target,
    TextSelection, UnconfirmedAllow,
};
use super::effect::Effect;
use super::nav::{Opened, Pane, Picked, Sideways, Wheel};
use super::prompt::{Filtered, Prompt};
use super::{App, Split, Tab};
use crate::dashboard::snapshot::Detail;

/// How many columns a table moves for a notch of the horizontal mouse wheel.
const WHEEL_COLUMNS: u16 = 4;

/// How many columns a table moves for a key.
const KEY_COLUMNS: u16 = 12;

impl App {
    /// The mouse wheel turned over `column`. It scrolls what is under the pointer, the list or
    /// the detail beside it, and leaves the selection and the keys where they are; with one pane
    /// on screen, that one.
    pub fn wheel(&mut self, column: u16, wheel: Wheel) {
        // The keys are over all else, so they scroll wherever the pointer is.
        if let Some(Prompt::Keys { scroll }) = &mut self.prompt {
            *scroll = wheel.scroll(*scroll);
            return;
        }
        if !self.wheel_passes() {
            return;
        }
        if self.tab == Tab::Log {
            match self.log.stack.last_mut() {
                Some(Opened {
                    detail: Detail::Diff(item),
                    ..
                }) => {
                    if let Some(pane) = self.diffs.get_mut(item) {
                        pane.scroll(pane.top.scroll(wheel));
                    }
                }
                Some(opened) => opened.scroll = wheel.scroll(opened.scroll),
                None => self.log.scroll = wheel.scroll(self.log.scroll),
            }
            return;
        }
        let over_list = if self.shows_both() {
            column < self.list_width()
        } else {
            self.list_has_keys()
        };
        if over_list {
            // Drawing keeps the list short of its end.
            if let Some(panes) = self.panes_mut() {
                panes.list_top = panes.list_top.scroll(wheel);
            }
            return;
        }
        self.keep_detail_on_screen();
        // Without a detail beside the list, there is nothing to scroll.
        if let Some(pane) = self.diff_on_top_mut() {
            pane.scroll(pane.top.scroll(wheel));
        } else if let Some(opened) = self.stack_mut().last_mut() {
            opened.scroll = wheel.scroll(opened.scroll);
        }
    }

    /// Opens the selection's detail beside the list, which keeps a scroll only once opened; the
    /// keys stay with the list.
    fn keep_detail_on_screen(&mut self) {
        if self.stack().is_empty()
            && let Some(detail) = self.selected_detail()
        {
            self.open(detail);
            self.keys_to_list();
        }
    }

    /// The horizontal mouse wheel turned over `column`, `row`: it scrolls the table there, if
    /// that is wider than its view. Returns whether that moved it, which is drawn again only
    /// then.
    pub fn wheel_sideways(&mut self, column: u16, row: u16, towards: Sideways) -> bool {
        if !self.wheel_passes() {
            return false;
        }
        let table = self
            .clickable
            .text
            .as_ref()
            .and_then(|text| text.table_under(Position::new(column, row)))
            .cloned();
        table.is_some_and(|table| self.scroll_table(&table, towards, WHEEL_COLUMNS))
    }

    /// `ctrl+h` and `ctrl+l`: scroll the first table on screen that is wider than its view.
    pub(super) fn scroll_first_table(&mut self, towards: Sideways) {
        let table = self
            .clickable
            .text
            .as_ref()
            .and_then(|text| text.tables.first())
            .cloned();
        if let Some(table) = table {
            self.scroll_table(&table, towards, KEY_COLUMNS);
        }
    }

    /// Scrolls `table` of the detail on screen by `columns`, as far as it goes; returns whether
    /// it moved.
    fn scroll_table(&mut self, table: &DrawnTable, towards: Sideways, columns: u16) -> bool {
        self.keep_detail_on_screen();
        let Some(opened) = self.stack_mut().last_mut() else {
            return false;
        };
        let scroll = opened.tables.entry(table.id).or_default();
        // The window may have grown since it was scrolled.
        let before = (*scroll).min(table.last_scroll);
        *scroll = match towards {
            Sideways::Left => before.saturating_sub(columns),
            Sideways::Right => before.saturating_add(columns).min(table.last_scroll),
        };
        *scroll != before
    }

    /// A click at `column`, `row`: the left button let go where it was pressed. On a link or a
    /// button it does what that does; on a tab it switches to it; on an entry of a list it selects
    /// it and gives the list the keys, and opens it when it was selected already; on the detail
    /// beside a list it gives the detail the keys; on the strip of a pane folded away it brings
    /// both back.
    pub fn click(&mut self, column: u16, row: u16) -> Option<Effect> {
        self.items.extending = None;
        if let Some(options) = self.clickable.options
            && matches!(
                self.prompt,
                Some(Prompt::Choose(_) | Prompt::Set(_) | Prompt::Model(_))
            )
        {
            return self.click_option(options, Position::new(column, row));
        }
        if !self.mouse_passes() {
            return None;
        }
        let position = Position::new(column, row);
        // The pointer is where it clicked, even without a report of its moves.
        self.pointer = Some(position);
        // Only the very next click confirms an allow.
        let unconfirmed = self.unconfirmed_allow.take();
        let clickable = &self.clickable;
        let in_detail = clickable
            .detail
            .is_some_and(|detail| detail.contains(position));
        if let Some(spot) = clickable.spot(position) {
            let target = spot.target.clone();
            // The filter of the log, the only prompt a click goes through, is taken as typed.
            self.prompt = None;
            return self.follow(target, in_detail, unconfirmed);
        }
        if let Some((tab, _)) = clickable
            .tabs
            .iter()
            .find(|(_, label)| label.contains(position))
        {
            self.tab = *tab;
            self.prompt = None;
            return None;
        }
        if clickable
            .strip
            .is_some_and(|strip| strip.contains(position))
        {
            self.split = Split::Both;
            return None;
        }
        if let Some(pane) = self.diff_on_top_mut()
            && pane.press(position)
        {
            if in_detail {
                self.keys_to_detail();
            }
            return None;
        }
        // On a transcript the cursor goes to the entry clicked; on its first line, the one with
        // the chevron, the entry opens or closes.
        if let Some(Opened {
            detail: Detail::Session(session),
            ..
        }) = self.on_screen()
            && let Some(pressed) = self
                .transcript_lines
                .get_mut(&session)
                .and_then(|lines| lines.press(position))
        {
            if in_detail {
                self.keys_to_detail();
            }
            if pressed.first_line {
                self.toggle_entry(session, pressed.block);
            }
            return None;
        }
        let clickable = &self.clickable;
        if let Some(list) = &clickable.list
            && list.area.contains(position)
        {
            let line = usize::from(row - list.area.y);
            if let Some(Some(entry)) = list.entries.get(line).copied() {
                self.click_entry(entry);
            }
            return None;
        }
        if in_detail {
            self.keys_to_detail();
        }
        None
    }

    /// A click on the choice, the set or the model input drawn with its options in `options`: an
    /// option of a choice or a model is picked, as enter picks it; a value of the set input is marked or unmarked, as
    /// space does. A click beside them does nothing.
    fn click_option(&mut self, options: DrawnOptions, position: Position) -> Option<Effect> {
        if !options.area.contains(position) {
            return None;
        }
        let line = options.first + usize::from(position.y - options.area.y);
        match self.prompt.take() {
            Some(Prompt::Choose(mut choice)) if line < choice.len() => {
                *choice.index_mut() = line;
                self.pick(choice)
            }
            Some(Prompt::Set(mut input)) => {
                self.pick_found(&mut input, line);
                self.prompt = Some(Prompt::Set(input));
                None
            }
            Some(Prompt::Model(input)) => {
                let models = self.models.get(&input.harness);
                if line < input.found(models).len() {
                    return input.picked(models, line);
                }
                self.prompt = Some(Prompt::Model(input));
                None
            }
            prompt => {
                self.prompt = prompt;
                None
            }
        }
    }

    /// Does what a click on a link or a button does; `in_detail` when it is in the detail beside
    /// the list, `unconfirmed` the click on allow before it.
    pub(super) fn follow(
        &mut self,
        target: Target,
        in_detail: bool,
        unconfirmed: Option<UnconfirmedAllow>,
    ) -> Option<Effect> {
        match target {
            Target::Open { detail, .. } => {
                // In place of the detail it is in, so ctrl+o goes back to it.
                if in_detail {
                    self.keys_to_detail();
                }
                self.open_link(detail);
                None
            }
            Target::Diff { item, .. } => {
                if in_detail {
                    self.keys_to_detail();
                }
                self.open_link(Detail::Diff(item));
                None
            }
            Target::Key { code, .. } => {
                // A key drawn in the detail beside the list is the detail's key.
                if in_detail {
                    self.keys_to_detail();
                }
                self.key(KeyEvent::from(code))
            }
            Target::Back { depth, .. } => {
                self.stack_mut().truncate(depth);
                if depth > 0
                    && let Some(panes) = self.panes_mut()
                {
                    panes.keys = Pane::Detail;
                }
                None
            }
            Target::Allow(request) => {
                if unconfirmed.is_some_and(|unconfirmed| self.confirms(unconfirmed, request)) {
                    return Some(Effect::Permit {
                        request,
                        answer: Permission::Allow,
                    });
                }
                self.unconfirmed_allow = Some(UnconfirmedAllow {
                    request,
                    at_ms: self.snapshot.now_ms,
                });
                None
            }
            Target::Deny(request) => Some(Effect::Permit {
                request,
                answer: Permission::Deny,
            }),
        }
    }

    /// Whether a click on allow for `request` confirms `unconfirmed`: the first click was on
    /// the same request, which still waits, not longer than [`CONFIRM_LASTS_MS`] ago.
    pub(super) fn confirms(&self, unconfirmed: UnconfirmedAllow, request: Request) -> bool {
        unconfirmed.request == request
            && self.snapshot.now_ms < unconfirmed.at_ms + CONFIRM_LASTS_MS
            && self
                .snapshot
                .waiting
                .iter()
                .any(|entry| entry.request() == Some(request))
    }

    /// What a click on `target` does, for the latest-event line while the pointer is over it.
    pub fn tip(&self, target: &Target) -> String {
        match target {
            Target::Allow(request)
                if self
                    .unconfirmed_allow
                    .is_some_and(|unconfirmed| unconfirmed.request == *request) =>
            {
                "allow: click again to confirm".to_owned()
            }
            Target::Open { .. }
            | Target::Diff { .. }
            | Target::Key { .. }
            | Target::Back { .. }
            | Target::Allow(_)
            | Target::Deny(_) => target.tip(),
        }
    }

    /// The pointer moved to `column`, `row`. Returns whether that took it onto or off a link, a
    /// button or a tab, which is drawn again only then.
    pub fn hover(&mut self, column: u16, row: u16) -> bool {
        let position = Position::new(column, row);
        self.pointer = Some(position);
        let under = self.hovered_at(position);
        let changed = under != self.hovered;
        self.hovered = under;
        changed
    }

    /// The terminal pane was focused, or left. Returns whether that changed anything, which is
    /// drawn again only then. Leaving it lets go of what is under the pointer.
    pub fn terminal_focus(&mut self, focused: bool) -> bool {
        if self.terminal_focused == focused {
            return false;
        }
        self.terminal_focused = focused;
        if !focused {
            self.pointer = None;
            self.hovered = None;
        }
        true
    }

    /// The link, button or tab at `position` as last drawn, while the mouse acts.
    pub(super) fn hovered_at(&self, position: Position) -> Option<Hovered> {
        if !self.mouse_passes() {
            return None;
        }
        self.clickable.hovered(position)
    }

    /// Selects the entry at `index` of the list on screen and gives the list the keys; opens it
    /// when it was selected already and the list had the keys, as enter would.
    pub(super) fn click_entry(&mut self, index: usize) {
        let picked = match self.tab {
            Tab::Now => {
                let rows = self.now_rows();
                self.now.selection.pick(&rows, index)
            }
            Tab::Tasks => {
                let rows = self.item_rows();
                self.items.list.selection.pick(&rows, index)
            }
            Tab::Agents => {
                let rows = self.agent_rows();
                self.agents.selection.pick(&rows, index)
            }
            Tab::Log => None,
        };
        let had_keys = self.list_has_keys();
        let Some(panes) = self.panes_mut() else {
            return;
        };
        match picked {
            None => {}
            Some(Picked::Again) if had_keys => {
                if let Some(detail) = self.selected_detail() {
                    self.open(detail);
                }
            }
            // A click on the selection only takes the keys from the detail.
            Some(Picked::Again) => panes.keys = Pane::List,
            // The details opened before give way to the selection's, which the list keeps on
            // screen from now on.
            Some(Picked::Moved) => {
                panes.stack.clear();
                panes.jumped_from.clear();
                panes.list_top = panes.list_top.follow();
            }
        }
    }

    /// The left button pressed at `column`, `row`: what it does waits for whether it is dragged.
    /// It lets go of the text selected.
    pub fn press(&mut self, column: u16, row: u16) {
        self.selection = None;
        self.left_button = LeftButton::Pressed(Position::new(column, row));
    }

    /// The pointer dragged to `column`, `row` with the left button down. From the text of a
    /// detail, it selects the text from where it was pressed. From elsewhere, the press clicks
    /// when the drag begins, and in a diff the drag selects lines from there.
    pub fn drag(&mut self, column: u16, row: u16) -> Option<Effect> {
        let position = Position::new(column, row);
        match self.left_button {
            LeftButton::Pressed(start) if start == position => None,
            LeftButton::Pressed(start) => {
                let text = self
                    .clickable
                    .text
                    .as_ref()
                    .filter(|text| self.mouse_passes() && text.area.contains(start));
                if let Some(text) = text {
                    self.selection = Some(TextSelection {
                        detail: text.detail.clone(),
                        anchor: text.point(start),
                        head: text.point(position),
                        text: String::new(),
                    });
                    self.left_button = LeftButton::Selecting;
                    return None;
                }
                self.left_button = LeftButton::Dragging;
                let effect = self.click(start.x, start.y);
                self.drag_lines(position);
                effect
            }
            LeftButton::Selecting => {
                if let (Some(selection), Some(text)) = (&mut self.selection, &self.clickable.text)
                    && text.detail == selection.detail
                {
                    selection.head = text.point(position);
                }
                None
            }
            LeftButton::Up | LeftButton::Dragging => {
                self.drag_lines(position);
                None
            }
        }
    }

    /// The left button let go. A press not dragged clicks where it was pressed; a selection made
    /// by the drag is copied, as last drawn.
    pub fn release(&mut self) -> Option<Effect> {
        match std::mem::take(&mut self.left_button) {
            LeftButton::Pressed(start) => self.click(start.x, start.y),
            LeftButton::Selecting => {
                let selection = self.selection.as_ref()?;
                if selection.text.is_empty() {
                    self.selection = None;
                    return None;
                }
                Some(Effect::Copy(selection.text.clone()))
            }
            LeftButton::Up | LeftButton::Dragging => None,
        }
    }

    /// The pointer dragged to `position`: in a diff, it selects lines from where it was pressed.
    fn drag_lines(&mut self, position: Position) {
        if !self.mouse_passes() {
            return;
        }
        if let Some(pane) = self.diff_on_top_mut() {
            pane.drag(position);
        }
    }

    /// Gives the keys to the list, leaving the details opened from it as they are.
    pub(super) fn keys_to_list(&mut self) {
        if let Some(panes) = self.panes_mut() {
            panes.keys = Pane::List;
        }
    }

    /// Gives the keys to the detail on screen beside the list: the one opened, else the
    /// selection's, if it has one.
    pub(super) fn keys_to_detail(&mut self) {
        if !self.list_has_keys() {
            return;
        }
        let Some(panes) = self.panes_mut() else {
            return;
        };
        if !panes.stack.is_empty() {
            panes.keys = Pane::Detail;
            return;
        }
        // The detail of the selection is on screen beside the list already: opening it only
        // gives it the keys.
        if let Some(detail) = self.selected_detail() {
            self.open(detail);
        }
    }

    /// Whether the wheel scrolls while the footer asks for something: where the mouse acts, and
    /// while a text is written, so what it answers can be read again. Clicks stay off then, so
    /// that none throws the text away.
    fn wheel_passes(&self) -> bool {
        match &self.prompt {
            Some(
                Prompt::Answer { .. }
                | Prompt::Comment { .. }
                | Prompt::LineComment { .. }
                | Prompt::Stop { .. },
            ) => true,
            None
            | Some(
                Prompt::Filter { .. }
                | Prompt::Verdict { .. }
                | Prompt::Choose(_)
                | Prompt::Set(_)
                | Prompt::Model(_)
                | Prompt::Quit
                | Prompt::Keys { .. },
            ) => self.mouse_passes(),
        }
    }

    /// Whether the mouse acts while the footer asks for something: only while the log is
    /// filtered, so the wheel goes through what matches.
    pub fn mouse_passes(&self) -> bool {
        match &self.prompt {
            None
            | Some(Prompt::Filter {
                list: Filtered::Log,
                ..
            }) => true,
            Some(
                Prompt::Filter {
                    list: Filtered::Items,
                    ..
                }
                | Prompt::Answer { .. }
                | Prompt::Verdict { .. }
                | Prompt::Comment { .. }
                | Prompt::LineComment { .. }
                | Prompt::Choose(_)
                | Prompt::Set(_)
                | Prompt::Model(_)
                | Prompt::Stop { .. }
                | Prompt::Quit
                | Prompt::Keys { .. },
            ) => false,
        }
    }
}
