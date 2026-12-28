//! The detail opened from a list, and the log.

use jiff::Timestamp;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::chrome::{SEPARATOR, button, draw_breadcrumb, session_crumb};
use super::lists::{RowLines, context_line, right_start};
use super::tables::{ShownTable, TextView, draw_tables};
use super::{
    BreakAt, KeysAt, TextRow, Themed, accent, ansi_text, break_line, draw_position, line_rows,
    padded, selection_bar, text_rows, themed,
};
use crate::dashboard::app::{
    App, Drawn, DrawnDetail, DrawnText, Opened, PlacedTable, Request, Scroll, Spot, Target,
    TextSelection,
};
use crate::dashboard::draw_diff;
use crate::dashboard::hint::{ALLOW, DENY, NEXT_SESSION};
use crate::dashboard::links;
use crate::dashboard::snapshot::Detail;
use crate::dashboard::snapshot::{InView, InboxEntry, Place, SessionInfo};
use crate::dashboard::transcript_lines::{EntryCursor, Extent, MARKS, OpenLines, TranscriptLines};
use crate::rendered::RenderedText;
use crate::theme;
use crate::transcript::Transcript;
use crate::view::SessionStatus;
use wf_core::id::TaskId;
use wf_core::session::EndReason;
use wf_daemon::proto::TranscriptCopy;

/// Draws a detail under its breadcrumb; adds to `drawn` where it was drawn, its links, and its
/// text with what the selection covers of it.
pub(super) fn draw_detail(
    frame: &mut Frame,
    app: &App,
    opened: Opened,
    area: Rect,
    drawn: &mut Drawn,
) {
    let spots = &mut drawn.clickable.spots;
    let [title, body] = Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(area);
    // The same margin as the lists.
    let body = Rect {
        x: body.x + 1,
        width: body.width.saturating_sub(1),
        ..body
    };
    spots.extend(draw_breadcrumb(frame, app, title));
    let in_view = app.in_view_of(&opened.detail);
    let selection = app
        .selection
        .as_ref()
        .filter(|selection| selection.detail == opened.detail);
    // Until the snapshot has caught up with what was opened, the detail stays empty.
    let (detail, text, item) = match &opened.detail {
        Detail::Task(id) => {
            let Some(InView::Task { text, .. }) = in_view else {
                return;
            };
            let asked = request_of(
                app,
                |entry| matches!(entry, InboxEntry::Permission { item: Some(item), .. } if item.id == *id),
            );
            let mut above = Vec::new();
            let mut asked_rows = 0;
            if let Some(asked) = &asked {
                let lines = asked.lines();
                let width = usize::from(padded(body).width).max(1);
                asked_rows = lines
                    .iter()
                    .map(|line| break_line(line.clone(), width, BreakAt::Edge).len())
                    .sum();
                above = lines;
                above.push(Line::default());
            }
            let shown = draw_scrolled(frame, above, text, &opened, body, app.base, selection);
            // A long request goes on as the text scrolls: it was read once its last row shows.
            let on_screen = shown.scroll.top()..shown.scroll.top() + usize::from(body.height);
            drawn.request = asked
                .filter(|_| on_screen.contains(&(asked_rows - 1)))
                .map(|asked| asked.request);
            (DrawnDetail::Text(shown.scroll), shown, Some(*id))
        }
        Detail::Bundle(_) => {
            let Some(InView::Bundle { text, .. }) = in_view else {
                return;
            };
            let shown = draw_scrolled(frame, Vec::new(), text, &opened, body, app.base, selection);
            (DrawnDetail::Text(shown.scroll), shown, None)
        }
        Detail::Agent(_) => {
            let Some(InView::Agent { text, .. }) = in_view else {
                return;
            };
            let shown = draw_scrolled(frame, Vec::new(), text, &opened, body, app.base, selection);
            (DrawnDetail::Text(shown.scroll), shown, None)
        }
        Detail::Flag(_) => {
            let Some(InView::Flag { text, .. }) = in_view else {
                return;
            };
            let shown = draw_scrolled(frame, Vec::new(), text, &opened, body, app.base, selection);
            (DrawnDetail::Text(shown.scroll), shown, None)
        }
        Detail::Session(_) => {
            let Some(InView::Session { info, successor }) = in_view else {
                return;
            };
            let (detail, shown, request) = draw_session(
                frame,
                app,
                info,
                successor.as_deref(),
                &opened,
                body,
                spots,
                selection,
            );
            drawn.request = request;
            (detail, shown, Some(info.task))
        }
        // Code is no text with links in it.
        Detail::Diff(id) => {
            let Some(pane) = app.diffs.get(id) else {
                return;
            };
            let body = match draw_diff::header_note(pane, app.snapshot.now_ms) {
                Some(note) => {
                    let [line, rest] =
                        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(body);
                    frame.render_widget(
                        Paragraph::new(Line::from(note).themed(theme::text_dimmed())),
                        line,
                    );
                    rest
                }
                None => body,
            };
            let (top, cursor) = draw_diff::draw_diff(frame, app, pane, body);
            drawn.detail = Some(DrawnDetail::Diff {
                area: body,
                top,
                cursor,
            });
            return;
        }
        Detail::WorkAt { item, comment } => {
            let Some(pane) = app.work_at.get(&(*item, *comment)) else {
                return;
            };
            let Some(InView::WorkAt { title, .. }) = in_view else {
                return;
            };
            let [line, body] =
                Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(body);
            frame.render_widget(
                Paragraph::new(Line::from(title.clone()).themed(theme::text_dimmed())),
                line,
            );
            let (top, cursor) = draw_diff::draw_diff(frame, app, pane, body);
            drawn.detail = Some(DrawnDetail::Diff {
                area: body,
                top,
                cursor,
            });
            return;
        }
    };
    let links = &app.snapshot.links;
    let found = links::find(frame.buffer_mut(), body, item, Some(&opened.detail), links);
    // The rows of a table that is cut off are searched whole.
    let in_table = |spot: &Spot| text.tables.iter().any(|table| table.has_row(spot.area.y));
    spots.extend(found.into_iter().filter(|spot| !in_table(spot)));
    for table in &text.tables {
        spots.extend(table.links(item, Some(&opened.detail), links));
    }
    drawn.detail = Some(detail);
    drawn.selected = text.selected;
    drawn.clickable.text = Some(DrawnText {
        detail: opened.detail,
        area: text.area,
        marks: text.marks,
        top: text.scroll.top(),
        tables: text.tables.into_iter().map(|table| table.drawn).collect(),
    });
}

/// A text as drawn: at what scroll, where its rows went, how many columns left of them the
/// dashboard marks, what the selection covers of them, and the tables too wide for the view.
pub(super) struct ShownText {
    pub scroll: Scroll,
    pub area: Rect,
    pub marks: u16,
    pub selected: Option<String>,
    pub tables: Vec<ShownTable>,
}

/// A text drawn in `area` at `scroll`, `marks` columns in, with its `tables` marked where they go
/// on and what `selection` covers of it highlighted. `row` gives a row of the text.
fn shown_text<'a>(
    frame: &mut Frame,
    area: Rect,
    scroll: Scroll,
    marks: u16,
    row: impl Fn(usize) -> Option<&'a TextRow>,
    tables: Vec<ShownTable>,
    selection: Option<&TextSelection>,
) -> ShownText {
    let view = TextView {
        area,
        marks,
        top: scroll.top(),
    };
    let selected = selection
        .map(|selection| draw_selection(frame.buffer_mut(), selection, view, row, &tables));
    // After the selection was read: the marks are not part of the text.
    for table in &tables {
        table.draw_marks(frame.buffer_mut());
    }
    ShownText {
        scroll,
        area,
        marks,
        selected,
        tables,
    }
}

/// Highlights what `selection` covers of the rows of a text drawn in `view`, leaving out the indent
/// a line continues under; returns the text it covers, a line broken at the edge in one piece
/// again, without the spaces at the ends of lines or the empty lines at its end. Of a table scrolled sideways, that is what shows.
fn draw_selection<'a>(
    buffer: &mut Buffer,
    selection: &TextSelection,
    view: TextView,
    row_of: impl Fn(usize) -> Option<&'a TextRow>,
    tables: &[ShownTable],
) -> String {
    let TextView { area, marks, top } = view;
    let (start, end) = selection.ends();
    let text_x = (area.x + marks).min(area.right());
    let highlight = Style::new().bg(Color::from(theme::accent_dimmed()));
    let continuation = |line: usize| row_of(line).and_then(|row| row.continues);
    let mut lines: Vec<String> = Vec::new();
    for line in start.line..=end.line {
        let Some(row) = line
            .checked_sub(top)
            .and_then(|row| u16::try_from(row).ok())
            .filter(|row| *row < area.height)
        else {
            continue;
        };
        let y = area.y + row;
        let continues = continuation(line);
        let indent = continues.map_or(0, |continues| continues.indent);
        // The row below goes on with this line, if the selection reaches it.
        let continued = continuation(line + 1).filter(|_| line < end.line);
        let from = if line == start.line { start.column } else { 0 }.max(indent);
        let to = if line == end.line {
            end.column.saturating_add(1)
        } else {
            continued.map_or(u16::MAX, |below| below.width_above)
        };
        let table = tables
            .iter()
            .find(|table| table.drawn.lines.contains(&line));
        let (from, to) = match table {
            Some(table) => (table.drawn.shown_column(from), table.drawn.shown_column(to)),
            None => (from, to),
        };
        let from_x = text_x.saturating_add(from).min(area.right());
        let to_x = text_x.saturating_add(to).min(area.right());
        let mut cells = String::new();
        let mut x = from_x;
        while x < to_x {
            let symbol = buffer[(x, y)].symbol();
            cells.push_str(symbol);
            // A wide character covers the cells after it, which hold no text of their own.
            let width = textwrap::core::display_width(symbol).max(1);
            x = x.saturating_add(u16::try_from(width).unwrap_or(1));
        }
        // Where the line goes on, the spaces it was broken after are part of it.
        let text = match continued {
            Some(_) => cells.as_str(),
            None => cells.trim_end(),
        };
        // The text is highlighted, not the spaces after it.
        let width = u16::try_from(textwrap::core::display_width(text)).unwrap_or(u16::MAX);
        buffer.set_style(Rect::new(from_x, y, width, 1), highlight);
        match lines.last_mut() {
            Some(last) if continues.is_some() => last.push_str(text),
            Some(_) | None => lines.push(text.to_owned()),
        }
    }
    // A drag below the text takes no empty rows with it.
    lines.join("\n").trim_end().to_owned()
}

/// Draws the full text of the selected row that opens no detail, where a detail would be: its
/// row may cut it short.
pub(super) fn draw_notice(frame: &mut Frame, app: &App, area: Rect) {
    let area = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(1),
        ..area
    };
    let area = padded(area);
    let width = usize::from(area.width);
    // The bar, its space and the indent of the code.
    let Some((title, paragraphs)) = app.selected_notice(width.saturating_sub(8)) else {
        return;
    };
    let text = crate::render::machine_notice_for(title, paragraphs, Some(width));
    frame.render_widget(Paragraph::new(ansi_text(&text)), area);
}

fn dimmed(text: String) -> Line<'static> {
    Line::from(format!(" {text}")).themed(theme::text_dimmed())
}

/// What a session's transcript view says while nothing of the transcript was read: a live session
/// of this device is being set up, and one of another device says what its copy came to.
fn no_transcript(session: &SessionInfo, copy: Option<&TranscriptCopy>) -> String {
    let Place::Elsewhere(device) = &session.place else {
        return match session.status {
            // The agent writes it once it starts, after the daemon has made and prepared the
            // session's repository.
            SessionStatus::Live => {
                "setting up: the agent starts once its repository is made and prepared".to_owned()
            }
            SessionStatus::Parked | SessionStatus::Ended { .. } => "no transcript yet".to_owned(),
        };
    };
    match copy {
        // Without a daemon nothing fetches it.
        None => format!("transcript on {device}"),
        Some(TranscriptCopy::Fetching) => format!("fetching the transcript from {device}"),
        Some(TranscriptCopy::CaughtUp | TranscriptCopy::Complete) => "no transcript yet".to_owned(),
        Some(TranscriptCopy::NoAnswer { reason, .. }) => format!(
            "{device} did not answer ({reason}), and nothing of the transcript was fetched before"
        ),
        Some(TranscriptCopy::NotHere { .. }) => {
            format!("{device} has no transcript of this session")
        }
    }
}

/// A permission request to be read before it is answered.
struct AskedFor<'a> {
    request: Request,
    agent: &'a str,
    item: Option<TaskId>,
    /// The command or call, whole, with characters that would not show written out.
    what: String,
}

/// The first permission request that waits among the entries `about` picks: the one the keys
/// answer.
fn request_of(app: &App, about: impl Fn(&InboxEntry) -> bool) -> Option<AskedFor<'_>> {
    app.snapshot
        .waiting
        .iter()
        .filter(|entry| about(entry))
        .find_map(|entry| {
            let InboxEntry::Permission {
                agent, item, what, ..
            } = entry
            else {
                return None;
            };
            Some(AskedFor {
                request: entry.request()?,
                agent,
                item: item.as_ref().map(|item| item.id),
                what: written_out(what),
            })
        })
}

/// `text` with its control characters written out, but for its line breaks: they would be left out
/// on screen, and what is allowed is to be read as it is.
fn written_out(text: &str) -> String {
    text.chars()
        .flat_map(|character| {
            let (kept, escaped) = if character.is_control() && character != '\n' {
                (None, Some(character.escape_default()))
            } else {
                (Some(character), None)
            };
            kept.into_iter().chain(escaped.into_iter().flatten())
        })
        .collect()
}

impl AskedFor<'_> {
    /// The request in full, above the text of its item.
    fn lines(&self) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(vec![
            themed("? ", theme::attention().bold()),
            themed(self.agent.to_owned(), theme::agent()),
            Span::raw(" wants:"),
        ])];
        lines.extend(
            self.what
                .lines()
                .map(|line| Line::from(format!("  {line}"))),
        );
        lines
    }
}

/// Draws a session's transcript, with its permission request under it, or once it ended, that it
/// did and the `successor` its item went on in, and the `selection` made in it; returns how it was
/// drawn and the request if its text is on screen to its end, and adds the answers to the request
/// and the key to the successor to `spots`.
#[expect(
    clippy::too_many_arguments,
    reason = "what it draws, where, and what is selected of it"
)]
pub(super) fn draw_session(
    frame: &mut Frame,
    app: &App,
    session: &SessionInfo,
    successor: Option<&SessionInfo>,
    opened: &Opened,
    body: Rect,
    spots: &mut Vec<Spot>,
    selection: Option<&TextSelection>,
) -> (DrawnDetail, ShownText, Option<Request>) {
    let copy = app.transcript_copies.get(&session.id);
    let laid_out = app
        .transcripts
        .get(&session.id)
        .and(app.transcript_lines.get(&session.id));
    let mut open = match (app.transcripts.get(&session.id), laid_out) {
        (None, _) => OpenLines {
            lines: vec![dimmed(no_transcript(session, copy)).into()],
            tables: Vec::new(),
        },
        (Some(transcript), Some(laid_out)) => {
            // A call left open when its session ended does not run on.
            let now = match session.status {
                SessionStatus::Live | SessionStatus::Parked => {
                    let now_ms = i64::try_from(app.snapshot.now_ms).unwrap_or(i64::MAX);
                    Some(Timestamp::from_millisecond(now_ms).unwrap_or(Timestamp::MAX))
                }
                SessionStatus::Ended { .. } => None,
            };
            let mut open = laid_out.open_lines(transcript, now);
            // The scroll position goes on the last row, where it would cover the state of a call.
            if !transcript.open_calls().is_empty() || !transcript.open_subagents().is_empty() {
                open.lines.push(Line::default().into());
            }
            open
        }
        (Some(_), None) => OpenLines {
            lines: Vec::new(),
            tables: Vec::new(),
        },
    };
    if let (Place::Elsewhere(device), Some(copy), Some(_)) =
        (&session.place, copy, app.transcripts.get(&session.id))
        && let Some(behind) = crate::session::copy_behind(device, copy)
    {
        open.lines.push(dimmed(behind).into());
    }
    let asked = request_of(app, |entry| {
        entry
            .request()
            .is_some_and(|request| request.session == session.id)
    });
    let (allow_text, deny_text) = (ALLOW.text(), DENY.text());
    let keys = [allow_text.as_str(), deny_text.as_str()].join(SEPARATOR);
    // The request beside the keys, over at most half of the detail.
    let mut asked_rows: Vec<Line> = asked
        .iter()
        .flat_map(|asked| {
            // The marker of the row, the indent and the space before the keys.
            let taken = textwrap::core::display_width(&keys) + 5;
            let width = usize::from(body.width).saturating_sub(taken).max(1);
            format!("wants: {}", asked.what)
                .lines()
                .flat_map(|line| break_line(Line::from(line.to_owned()), width, BreakAt::Edge))
                .collect::<Vec<_>>()
        })
        .collect();
    let most_rows = usize::from(body.height / 2).max(1);
    let cut = asked_rows.len() > most_rows;
    asked_rows.truncate(most_rows);
    if cut && let Some(last) = asked_rows.last_mut() {
        last.push_span("…");
    }
    let transcript = app.transcripts.get(&session.id);
    let bottom = context_line(
        transcript.and_then(Transcript::model),
        transcript.and_then(Transcript::usage),
    );
    let ended = match session.status {
        SessionStatus::Live | SessionStatus::Parked => None,
        SessionStatus::Ended { reason, .. } => Some(reason),
    };
    let [body, bar, ended_bar, context] = Layout::vertical([
        Constraint::Fill(1),
        Constraint::Length(u16::try_from(asked_rows.len()).unwrap_or(u16::MAX)),
        Constraint::Length(u16::from(ended.is_some())),
        Constraint::Length(u16::from(bottom.is_some())),
    ])
    .areas(body);
    if let Some(line) = bottom {
        frame.render_widget(Paragraph::new(line), context);
    }
    let shown = match laid_out {
        Some(laid_out) => {
            let (shown, cursor) =
                draw_transcript(frame, app, laid_out, &open, opened, body, selection);
            let detail = DrawnDetail::Transcript {
                session: session.id,
                area: body,
                scroll: shown.scroll,
                cursor,
            };
            (detail, shown)
        }
        None => {
            let lines: Vec<Line> = open.lines.iter().map(|row| row.line.clone()).collect();
            let scroll = draw_lines(frame, &lines, opened.scroll, body, app.base);
            let row = |index: usize| open.lines.get(index);
            let shown = shown_text(frame, padded(body), scroll, 0, row, Vec::new(), selection);
            (DrawnDetail::Text(scroll), shown)
        }
    };
    let mut readable = None;
    if let Some(asked) = asked {
        // A cut one is read on its item, if it has one.
        readable = (!cut || asked.item.is_none()).then_some(asked.request);
        let mut rows = asked_rows.into_iter();
        let mut first = vec![themed("? ", theme::attention().bold())];
        first.extend(rows.next().unwrap_or_default().spans);
        let row = RowLines::new(app, false, bar.width);
        let right = Line::from(themed(keys.clone(), theme::key()));
        let first = row.lines(first, Some(right), Vec::new()).remove(0);
        let allow = right_start(&first, &keys);
        let width = textwrap::core::display_width;
        let deny = allow + width(&allow_text) + width(SEPARATOR);
        let first_row = Rect {
            height: bar.height.min(1),
            ..bar
        };
        for (start, text, target) in [
            (allow, &allow_text, Target::Allow(asked.request)),
            (deny, &deny_text, Target::Deny(asked.request)),
        ] {
            spots.push(button(first_row, start, width(text), target));
        }
        let rest = rows.map(|mut line| {
            line.spans.insert(0, Span::raw("   "));
            line
        });
        let lines: Vec<Line> = std::iter::once(first).chain(rest).collect();
        frame.render_widget(Paragraph::new(lines), bar);
    }
    if let Some(reason) = ended {
        let mut line = vec![
            themed("■ ", theme::text_dimmed()),
            Span::raw(format!("ended: {}", reason.label())),
        ];
        let next = NEXT_SESSION.text();
        let right = successor.map(|successor| {
            line.push(Span::raw(match reason {
                EndReason::LeaseExpired | EndReason::DeviceRemoved => " · taken over by ",
                EndReason::Outclaimed => " · claimed first by ",
                EndReason::Submitted
                | EndReason::Reviewed
                | EndReason::Supervised
                | EndReason::Released
                | EndReason::TimedOut
                | EndReason::Failed
                | EndReason::Cancelled
                | EndReason::Interrupted
                | EndReason::Diagnosed
                | EndReason::MachineFault(_) => " · its task goes on in ",
            }));
            line.extend(session_crumb(app, successor));
            if let Place::Elsewhere(device) = &successor.place {
                line.push(Span::raw(format!(" on {device}")));
            }
            Line::from(themed(next.clone(), theme::key()))
        });
        let first = RowLines::new(app, false, ended_bar.width)
            .lines(line, right, Vec::new())
            .remove(0);
        if successor.is_some() {
            let start = right_start(&first, &next);
            let width = textwrap::core::display_width(&next);
            if let Some(target) = NEXT_SESSION.target(None) {
                spots.push(button(ended_bar, start, width, target));
            }
        }
        frame.render_widget(Paragraph::new(first), ended_bar);
    }
    let (detail, shown) = shown;
    (detail, shown, readable)
}

/// Draws the lines of a transcript then those of `open`, as [`draw_scrolled`] does, each entry with the
/// chevron of how much of it is shown on its first line (`▸` abridged, `▾` in full, as a file of
/// a diff folded or not), the cursor's bar along the entry it is on, and the `selection` made in
/// it; returns how it was drawn and the cursor it was drawn at, the cursor kept on screen.
fn draw_transcript(
    frame: &mut Frame,
    app: &App,
    laid_out: &TranscriptLines,
    open: &OpenLines,
    opened: &Opened,
    area: Rect,
    selection: Option<&TextSelection>,
) -> (ShownText, EntryCursor) {
    let height = usize::from(area.height);
    let lines = laid_out.lines();
    let (scroll, cursor) = laid_out.placed(opened.scroll, open.lines.len(), height);
    let cursor_lines = laid_out
        .block_of(cursor)
        .and_then(|block| laid_out.entry(block))
        .map(|entry| entry.lines.clone())
        .unwrap_or_default();
    let accent = accent(app, KeysAt::Detail);
    let shown: Vec<Line> = lines
        .iter()
        .chain(&open.lines)
        .enumerate()
        .skip(scroll.top())
        .take(height)
        .map(|(index, row)| {
            let bar = if cursor_lines.contains(&index) {
                selection_bar(accent)
            } else {
                Span::raw(" ")
            };
            let entry = laid_out
                .entry_at(index)
                .and_then(|block| laid_out.entry(block))
                .filter(|entry| entry.lines.start == index);
            let chevron = match entry.map(|entry| entry.extent) {
                Some(Extent::Abridged) => "▸ ",
                Some(Extent::Full) => "▾ ",
                Some(Extent::Whole) | None => "  ",
            };
            let mut line = row.line.clone();
            line.spans
                .splice(0..0, [bar, themed(chevron, theme::text_dimmed())]);
            line
        })
        .collect();
    let text = padded(area);
    frame.render_widget(Paragraph::new(shown), text);
    let view = TextView {
        area: text,
        marks: MARKS,
        top: scroll.top(),
    };
    let open_tables = open.tables.iter().map(|placed| PlacedTable {
        id: placed.id,
        table: placed.table.moved_down(lines.len()),
    });
    let row = |index: usize| {
        lines
            .get(index)
            .or_else(|| open.lines.get(index - lines.len()))
    };
    let tables = draw_tables(
        frame.buffer_mut(),
        view,
        laid_out.tables().chain(open_tables),
        &opened.tables,
        |index| row(index).map(|row| &row.line),
        app.base,
    );
    let shown = shown_text(frame, text, scroll, MARKS, row, tables, selection);
    let last_top = (lines.len() + open.lines.len()).saturating_sub(height);
    draw_position(frame, area, scroll.top(), last_top, app.base);
    (shown, cursor)
}

/// Draws the lines `above` and then `text` at the scroll of `opened`, kept to what they allow, as
/// [`draw_lines`] does, with the `selection` made in it; a line too wide for `area` without its
/// last column is broken at its edge and continues under its indent, but the lines of a table stay
/// whole and are drawn from the column the table is scrolled to. Returns how it was drawn.
pub(super) fn draw_scrolled(
    frame: &mut Frame,
    above: Vec<Line<'static>>,
    text: &RenderedText,
    opened: &Opened,
    area: Rect,
    base: Style,
    selection: Option<&TextSelection>,
) -> ShownText {
    let width = usize::from(padded(area).width).max(1);
    let mut rows: Vec<TextRow> = above
        .into_iter()
        .flat_map(|line| line_rows(line, width))
        .collect();
    let (below, tables) = text_rows(text, width);
    let tables: Vec<PlacedTable> = PlacedTable::of_block(0, rows.len(), &tables).collect();
    rows.extend(below);
    let last_top = rows.len().saturating_sub(usize::from(area.height));
    let scroll = opened.scroll.within(last_top);
    draw_rows(frame, rows.iter().map(|row| &row.line), scroll, area);
    let view = TextView {
        area: padded(area),
        marks: 0,
        top: scroll.top(),
    };
    let tables = draw_tables(
        frame.buffer_mut(),
        view,
        tables,
        &opened.tables,
        |index| rows.get(index).map(|row| &row.line),
        base,
    );
    let shown = shown_text(
        frame,
        view.area,
        scroll,
        0,
        |index| rows.get(index),
        tables,
        selection,
    );
    draw_position(frame, area, scroll.top(), last_top, base);
    shown
}

/// Draws `lines`, wrapped already to `area` without its last column, at `scroll`, kept to what
/// they allow; returns the scroll they were drawn at.
pub(super) fn draw_lines(
    frame: &mut Frame,
    lines: &[Line<'static>],
    scroll: Scroll,
    area: Rect,
    base: Style,
) -> Scroll {
    let last_top = lines.len().saturating_sub(usize::from(area.height));
    let scroll = scroll.within(last_top);
    draw_rows(frame, lines.iter(), scroll, area);
    draw_position(frame, area, scroll.top(), last_top, base);
    scroll
}

/// Draws the `rows` on screen at `scroll`, in `area` without its last column. Only those are handed
/// to ratatui, so a frame costs what is shown rather than all there is.
fn draw_rows<'a>(
    frame: &mut Frame,
    rows: impl Iterator<Item = &'a Line<'static>>,
    scroll: Scroll,
    area: Rect,
) {
    let shown: Vec<Line> = rows
        .skip(scroll.top())
        .take(usize::from(area.height))
        .cloned()
        .collect();
    frame.render_widget(Paragraph::new(shown), padded(area));
}

pub(super) fn draw_log(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    spots: &mut Vec<Spot>,
) -> Option<Scroll> {
    let area = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(1),
        ..area
    };
    let shown = app.shown_log();
    if shown.lines().is_empty() {
        let empty = if app.log.filter.is_empty() {
            "no events yet"
        } else {
            "no events match the filter"
        };
        frame.render_widget(Paragraph::new(empty).themed(theme::text_dimmed()), area);
        return None;
    }
    let scroll = draw_lines(frame, shown.lines(), app.log.scroll, area, app.base);
    spots.extend(links::find(
        frame.buffer_mut(),
        area,
        None,
        None,
        &app.snapshot.links,
    ));
    Some(scroll)
}
