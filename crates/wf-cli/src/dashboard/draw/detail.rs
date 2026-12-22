//! The detail opened from a list, and the log.

use jiff::Timestamp;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::Paragraph;

use super::chrome::{SEPARATOR, button, draw_breadcrumb, session_crumb};
use super::lists::{RowLines, context_line, right_start};
use super::{
    BreakAt, KeysAt, Themed, accent, ansi_text, break_line, continued_indent, draw_position,
    padded, selection_bar, themed,
};
use crate::dashboard::app::{
    App, Drawn, DrawnDetail, DrawnText, Opened, Request, Scroll, Spot, Target, TextSelection,
};
use crate::dashboard::draw_diff;
use crate::dashboard::hint::{ALLOW, DENY, NEXT_SESSION};
use crate::dashboard::links;
use crate::dashboard::snapshot::Detail;
use crate::dashboard::snapshot::{InView, InboxEntry, Place, SessionInfo};
use crate::dashboard::transcript_lines::{EntryCursor, Extent, MARKS, TranscriptLines};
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
        Detail::Item(id) => {
            let Some(InView::Item { text, .. }) = in_view else {
                return;
            };
            let mut text = ansi_text(text);
            let asked = request_of(
                app,
                |entry| matches!(entry, InboxEntry::Permission { item: Some(item), .. } if item.id == *id),
            );
            let mut asked_rows = 0;
            if let Some(asked) = &asked {
                let lines = asked.lines();
                let width = usize::from(padded(body).width).max(1);
                asked_rows = lines
                    .iter()
                    .map(|line| break_line(line.clone(), width, BreakAt::Edge).len())
                    .sum();
                text.lines
                    .splice(0..0, lines.into_iter().chain([Line::default()]));
            }
            let shown = draw_scrolled(frame, text, opened.scroll, body, app.base, selection);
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
            let text = ansi_text(text);
            let shown = draw_scrolled(frame, text, opened.scroll, body, app.base, selection);
            (DrawnDetail::Text(shown.scroll), shown, None)
        }
        Detail::Agent(_) => {
            let Some(InView::Agent { text, .. }) = in_view else {
                return;
            };
            let text = ansi_text(text);
            let shown = draw_scrolled(frame, text, opened.scroll, body, app.base, selection);
            (DrawnDetail::Text(shown.scroll), shown, None)
        }
        Detail::Flag(_) => {
            let Some(InView::Flag { text, .. }) = in_view else {
                return;
            };
            let text = ansi_text(text);
            let shown = draw_scrolled(frame, text, opened.scroll, body, app.base, selection);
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
                opened.scroll,
                body,
                spots,
                selection,
            );
            drawn.request = request;
            (detail, shown, Some(info.item))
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
    spots.extend(links::find(
        frame.buffer_mut(),
        body,
        item,
        Some(&opened.detail),
        &app.snapshot.links,
    ));
    drawn.detail = Some(detail);
    drawn.selected = text.selected;
    drawn.clickable.text = Some(DrawnText {
        detail: opened.detail,
        area: text.area,
        marks: text.marks,
        top: text.scroll.top(),
    });
}

/// A text as drawn: at what scroll, where its rows went, how many columns left of them the
/// dashboard marks, and what the selection covers of them.
pub(super) struct ShownText {
    pub scroll: Scroll,
    pub area: Rect,
    pub marks: u16,
    pub selected: Option<String>,
}

/// A text drawn in `area` at `scroll`, `marks` columns in, with what `selection` covers of it
/// highlighted. `continued` holds the columns of the indent each line continues under, which the
/// dashboard draws rather than the text; a line not in it has none.
fn shown_text(
    frame: &mut Frame,
    area: Rect,
    scroll: Scroll,
    marks: u16,
    continued: &[u16],
    selection: Option<&TextSelection>,
) -> ShownText {
    let selected = selection.map(|selection| {
        draw_selection(
            frame.buffer_mut(),
            selection,
            area,
            marks,
            scroll.top(),
            continued,
        )
    });
    ShownText {
        scroll,
        area,
        marks,
        selected,
    }
}

/// Highlights what `selection` covers of the rows of a text drawn in `area` from its line `top`,
/// `marks` columns in, leaving out the indent a line continues under; returns the text it
/// covers, a line for each row, without the spaces at their ends or the empty rows at its end.
fn draw_selection(
    buffer: &mut Buffer,
    selection: &TextSelection,
    area: Rect,
    marks: u16,
    top: usize,
    continued: &[u16],
) -> String {
    let (start, end) = selection.ends();
    let text_x = (area.x + marks).min(area.right());
    let highlight = Style::new().bg(Color::from(theme::accent_dimmed()));
    let mut lines = Vec::new();
    for line in start.line..=end.line {
        let Some(row) = line
            .checked_sub(top)
            .and_then(|row| u16::try_from(row).ok())
            .filter(|row| *row < area.height)
        else {
            continue;
        };
        let y = area.y + row;
        let indent = continued.get(line).copied().unwrap_or(0);
        let from = if line == start.line { start.column } else { 0 }.max(indent);
        let to = if line == end.line {
            end.column.saturating_add(1)
        } else {
            u16::MAX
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
        let text = cells.trim_end();
        // The text is highlighted, not the spaces after it.
        let width = u16::try_from(textwrap::core::display_width(text)).unwrap_or(u16::MAX);
        buffer.set_style(Rect::new(from_x, y, width, 1), highlight);
        lines.push(text.to_owned());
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
    scroll: Scroll,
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
        (None, _) => vec![dimmed(no_transcript(session, copy))],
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
                open.push(Line::default());
            }
            open
        }
        (Some(_), None) => Vec::new(),
    };
    if let (Place::Elsewhere(device), Some(copy), Some(_)) =
        (&session.place, copy, app.transcripts.get(&session.id))
        && let Some(behind) = crate::session::copy_behind(device, copy)
    {
        open.push(dimmed(behind));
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
                draw_transcript(frame, app, laid_out, &open, scroll, body, selection);
            let detail = DrawnDetail::Transcript {
                session: session.id,
                area: body,
                scroll: shown.scroll,
                cursor,
            };
            (detail, shown)
        }
        None => {
            let scroll = draw_lines(frame, &[], &open, scroll, body, app.base);
            let shown = shown_text(frame, padded(body), scroll, 0, &[], selection);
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
                EndReason::LeaseExpired => " · taken over by ",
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
                | EndReason::MachineFault(_) => " · its item goes on in ",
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

/// Draws the lines of a transcript then `more`, as [`draw_lines`] does, each entry with the
/// chevron of how much of it is shown on its first line (`▸` abridged, `▾` in full, as a file of
/// a diff folded or not), the cursor's bar along the entry it is on, and the `selection` made in
/// it; returns how it was drawn and the cursor it was drawn at, the cursor kept on screen.
fn draw_transcript(
    frame: &mut Frame,
    app: &App,
    laid_out: &TranscriptLines,
    more: &[Line<'static>],
    scroll: Scroll,
    area: Rect,
    selection: Option<&TextSelection>,
) -> (ShownText, EntryCursor) {
    let height = usize::from(area.height);
    let lines = laid_out.lines();
    let (scroll, cursor) = laid_out.placed(scroll, more.len(), height);
    let cursor_lines = laid_out
        .block_of(cursor)
        .and_then(|block| laid_out.entry(block))
        .map(|entry| entry.lines.clone())
        .unwrap_or_default();
    let accent = accent(app, KeysAt::Detail);
    let shown: Vec<Line> = lines
        .iter()
        .chain(more)
        .enumerate()
        .skip(scroll.top())
        .take(height)
        .map(|(index, line)| {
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
            let mut line = line.clone();
            line.spans
                .splice(0..0, [bar, themed(chevron, theme::text_dimmed())]);
            line
        })
        .collect();
    let text = padded(area);
    frame.render_widget(Paragraph::new(shown), text);
    let shown = shown_text(frame, text, scroll, MARKS, &[], selection);
    let last_top = (lines.len() + more.len()).saturating_sub(height);
    draw_position(frame, area, scroll.top(), last_top, app.base);
    (shown, cursor)
}

/// Draws `text` at `scroll`, kept to what the text allows, as [`draw_lines`] does, with the
/// `selection` made in it; a line too wide for `area` without its last column is broken at its
/// edge and continues under its indent. Returns how it was drawn.
pub(super) fn draw_scrolled(
    frame: &mut Frame,
    text: Text<'static>,
    scroll: Scroll,
    area: Rect,
    base: Style,
    selection: Option<&TextSelection>,
) -> ShownText {
    let width = usize::from(padded(area).width).max(1);
    let mut rows: Vec<Line<'static>> = Vec::new();
    let mut continued: Vec<u16> = Vec::new();
    for line in text.lines {
        let indent = u16::try_from(continued_indent(&line, width)).unwrap_or(0);
        let broken = break_line(line, width, BreakAt::Edge);
        continued.push(0);
        continued.extend(std::iter::repeat_n(indent, broken.len() - 1));
        rows.extend(broken);
    }
    let scroll = draw_lines(frame, &rows, &[], scroll, area, base);
    shown_text(frame, padded(area), scroll, 0, &continued, selection)
}

/// Draws `lines` then `more`, wrapped already to `area` without its last column, at `scroll`,
/// kept to what they allow; returns the scroll they were drawn at. Only the lines on screen are
/// handed to ratatui, so a frame costs what is shown rather than all there is.
pub(super) fn draw_lines(
    frame: &mut Frame,
    lines: &[Line<'static>],
    more: &[Line<'static>],
    scroll: Scroll,
    area: Rect,
    base: Style,
) -> Scroll {
    let height = usize::from(area.height);
    let last_top = (lines.len() + more.len()).saturating_sub(height);
    let scroll = scroll.within(last_top);
    let shown: Vec<Line> = lines
        .iter()
        .chain(more)
        .skip(scroll.top())
        .take(height)
        .cloned()
        .collect();
    frame.render_widget(Paragraph::new(shown), padded(area));
    draw_position(frame, area, scroll.top(), last_top, base);
    scroll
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
    let scroll = draw_lines(frame, shown.lines(), &[], app.log.scroll, area, app.base);
    spots.extend(links::find(
        frame.buffer_mut(),
        area,
        None,
        None,
        &app.snapshot.links,
    ));
    Some(scroll)
}
