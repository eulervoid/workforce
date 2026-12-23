//! The tables of a text wider than its view, each scrolled sideways by itself.

use std::collections::BTreeMap;

use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use wf_core::id::TaskId;

use crate::dashboard::app::{DrawnTable, PlacedTable, Spot, TableId};
use crate::dashboard::links;
use crate::dashboard::snapshot::{Detail, Links};
use crate::theme;

/// Where the rows of a text are drawn: from its line `top` in `area`, `marks` columns in.
#[derive(Clone, Copy)]
pub(super) struct TextView {
    pub area: Rect,
    pub marks: u16,
    pub top: usize,
}

/// A table drawn at its scroll.
pub(super) struct ShownTable {
    pub drawn: DrawnTable,
    /// Where the part of it on screen went, without its indent.
    area: Rect,
    /// Its rows on screen in their whole width, indent included.
    whole: Buffer,
}

/// Draws those of `tables` that are on screen and too wide for `view`, each at its place in
/// `scrolls`, over their rows as cut off at the edge. `line` gives a line of the text.
pub(super) fn draw_tables<'a>(
    buffer: &mut Buffer,
    view: TextView,
    tables: impl IntoIterator<Item = PlacedTable>,
    scrolls: &BTreeMap<TableId, u16>,
    line: impl Fn(usize) -> Option<&'a Line<'static>>,
    base: Style,
) -> Vec<ShownTable> {
    let bottom = view.top + usize::from(view.area.height);
    tables
        .into_iter()
        .filter_map(|PlacedTable { id, table }| {
            let first = table.lines.start.max(view.top);
            let last = table.lines.end.min(bottom);
            let height = columns(last.checked_sub(first).filter(|rows| *rows > 0)?);
            let indent = columns(table.indent);
            let left = view
                .area
                .x
                .saturating_add(view.marks)
                .saturating_add(indent);
            let room = view
                .area
                .right()
                .checked_sub(left)
                .filter(|room| *room > 0)?;
            let last_scroll = columns(table.width)
                .checked_sub(room)
                .filter(|last| *last > 0)?;
            let scroll = scrolls.get(&id).copied().unwrap_or(0).min(last_scroll);

            let whole_width = indent.saturating_add(columns(table.width));
            let mut whole = Buffer::empty(Rect::new(0, 0, whole_width, height));
            whole.set_style(whole.area, base);
            for (row, index) in (0..height).zip(first..last) {
                if let Some(line) = line(index) {
                    whole.set_line(0, row, line, whole_width);
                }
            }
            let area = Rect {
                x: left,
                y: view.area.y + columns(first - view.top),
                width: room,
                height,
            };
            let window = indent.saturating_add(scroll);
            for row in 0..height {
                for column in 0..room {
                    let from = window.saturating_add(column).min(whole_width - 1);
                    buffer[(area.x + column, area.y + row)] = cell_in_window(
                        &whole,
                        from,
                        row,
                        window..window.saturating_add(room),
                        base,
                    );
                }
            }
            let drawn = DrawnTable {
                id,
                lines: table.lines,
                indent,
                scroll,
                last_scroll,
            };
            Some(ShownTable { drawn, area, whole })
        })
        .collect()
}

/// The cell of `whole` at `column` as seen through `window`: a space for a wide character that
/// is only half in it.
fn cell_in_window(
    whole: &Buffer,
    column: u16,
    row: u16,
    window: std::ops::Range<u16>,
    base: Style,
) -> Cell {
    let is_wide = |column: u16| textwrap::core::display_width(whole[(column, row)].symbol()) > 1;
    let starts_before = column == window.start && column > 0 && is_wide(column - 1);
    let ends_after = column + 1 == window.end && is_wide(column);
    if starts_before || ends_after {
        let mut space = Cell::EMPTY;
        space.set_style(base);
        space
    } else {
        whole[(column, row)].clone()
    }
}

impl ShownTable {
    /// Marks on each row that the table goes on to the left or right: beside its columns, where
    /// neither covers its text.
    pub(super) fn draw_marks(&self, buffer: &mut Buffer) {
        let DrawnTable {
            scroll,
            last_scroll,
            ..
        } = self.drawn;
        let before = (scroll > 0).then(|| (self.area.x.saturating_sub(1), "‹"));
        let after = (scroll < last_scroll).then(|| (self.area.right(), "›"));
        for (x, mark) in before.into_iter().chain(after) {
            for y in self.area.top()..self.area.bottom() {
                if let Some(cell) = buffer.cell_mut((x, y)) {
                    cell.set_symbol(mark).set_style(theme::text_dimmed());
                }
            }
        }
    }

    /// Whether `row` of the screen is one of the table's.
    pub(super) fn has_row(&self, row: u16) -> bool {
        (self.area.top()..self.area.bottom()).contains(&row)
    }

    /// The links on its rows, as [`links::find`] finds them in the whole rows, so that one cut
    /// off at the edge is still the link it is; where they are on screen.
    pub(super) fn links(
        &self,
        item: Option<TaskId>,
        shown: Option<&Detail>,
        links: &Links,
    ) -> Vec<Spot> {
        let window = Rect {
            x: self.drawn.indent.saturating_add(self.drawn.scroll),
            y: 0,
            ..self.area
        };
        links::find(&self.whole, self.whole.area, item, shown, links)
            .into_iter()
            .filter(|spot| spot.area.intersects(window))
            .map(|spot| {
                let seen = spot.area.intersection(window);
                Spot {
                    area: Rect {
                        x: self.area.x + (seen.x - window.x),
                        y: self.area.y + seen.y,
                        ..seen
                    },
                    ..spot
                }
            })
            .collect()
    }
}

/// A count of columns or rows as ratatui has it.
fn columns(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}
