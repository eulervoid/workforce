//! The lists of the tabs: their rows, and the list drawn beside or in place of a detail.

use std::collections::BTreeMap;

use ratatui::Frame;
use ratatui::layout::{Rect, Size};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use wf_core::graph::{HeldBy, Readiness};
use wf_core::id::HashId;
use wf_core::policy::BranchName;

use super::chrome::button;
use super::{KeysAt, SPINNER, Themed, accent, ansi_text, list_top, selection_bar, themed};
use crate::cli::{TaskGrouping, TaskOrder};
use crate::dashboard::app::{
    AgentRow, App, ClickableList, FinishedTasks, FirstRow, Heading, ItemRow, ListedGroup, NowRow,
    ShownBundles, Spot, Target, bundle_titles_fit, drafts_label,
};
use crate::dashboard::snapshot::{
    AgentInfo, InboxEntry, MemberStanding, MentionEntry, MergingEntry, Place, RowItem, SessionInfo,
};
use crate::render;
use crate::text::{self, duration, prefix_within};
use crate::theme;
use crate::transcript::{self, Now, Transcript};
use crate::view::{
    AgentView, BundleRefView, BundleSummary, DevicePresence, DeviceStatus, SessionStatus,
    TaskSummary,
};
use wf_core::id::TaskId;
use wf_core::inbox::PrincipalReviewReason;
use wf_core::shown::ShownState;
use wf_core::stats::{AgentStats, ProjectStats};
use wf_harness::UsageUpdate;

/// The lines of a list in an area of a size.
pub(super) type ListLines = fn(&App, Size) -> ListText;

/// The lines of a list, with the entry each shows.
#[derive(Default)]
pub(super) struct ListText {
    lines: Vec<Line<'static>>,
    /// For each line, the entry it shows by its place among the entries; `None` for a line that
    /// is no entry.
    entries: Vec<Option<usize>>,
    /// The line the selection starts on.
    selected_line: Option<usize>,
    /// How many entries there are so far.
    count: usize,
    buttons: Vec<ListButton>,
}

/// A button on a line of a list, `start` columns into it.
pub(super) struct ListButton {
    line: usize,
    start: usize,
    width: usize,
    target: Target,
}

impl ListText {
    /// A line that is no entry: a heading, a blank line or a note.
    fn push(&mut self, line: Line<'static>) {
        self.lines.push(line);
        self.entries.push(None);
    }

    /// The lines of the next entry.
    fn entry(&mut self, lines: Vec<Line<'static>>, selected: bool) {
        if selected {
            self.selected_line = Some(self.lines.len());
        }
        self.entries
            .extend(std::iter::repeat_n(Some(self.count), lines.len()));
        self.lines.extend(lines);
        self.count += 1;
    }
}

/// Draws a list from where it was, moved only as far as keeps the selection on screen unless the
/// wheel scrolled it away; returns the first line drawn, and what of the list is on screen.
pub(super) fn draw_list(
    frame: &mut Frame,
    app: &App,
    list_lines: ListLines,
    area: Rect,
    spots: &mut Vec<Spot>,
) -> (usize, ClickableList) {
    let previous = app
        .panes()
        .map_or(FirstRow::Follows(0), |panes| panes.list_top);
    // Nothing of it fits: it stays where it was.
    if area.is_empty() {
        let entries = Vec::new();
        return (previous.line(), ClickableList { area, entries });
    }
    let list = list_lines(app, area.as_size());
    let top = match previous {
        FirstRow::Follows(previous) => list_top(
            previous,
            list.selected_line,
            list.lines.len(),
            usize::from(area.height),
        ),
        FirstRow::Scrolled(top) => {
            top.min(list.lines.len().saturating_sub(usize::from(area.height)))
        }
    };
    let scroll = u16::try_from(top).unwrap_or(u16::MAX);
    frame.render_widget(Paragraph::new(list.lines).scroll((scroll, 0)), area);
    let height = usize::from(area.height);
    let bottom = (top + height).min(list.entries.len());
    // What is out of view, counted in entries rather than lines.
    let mut indicators = Vec::new();
    let above = entries_among(&list.entries[..top.min(bottom)]);
    if above > 0 {
        indicators.push(draw_indicator(
            frame,
            row(area, 0),
            &format!("  ↑ {above}"),
            app.base,
        ));
    }
    let below = entries_among(&list.entries[bottom..]);
    if below > 0 {
        let last = area.height.saturating_sub(1);
        indicators.push(draw_indicator(
            frame,
            row(area, last),
            &format!("  ↓ {below}"),
            app.base,
        ));
    }
    for ListButton {
        line,
        start,
        width,
        target,
    } in list.buttons
    {
        if (top..top + height).contains(&line) {
            let spot = button(row(area, (line - top) as u16), start, width, target);
            // A button under an indicator is not on screen: a click there is one on its row.
            if !indicators
                .iter()
                .any(|indicator| indicator.intersects(spot.area))
            {
                spots.push(spot);
            }
        }
    }
    let entries = list
        .entries
        .into_iter()
        .skip(top)
        .take(usize::from(area.height))
        .collect();
    (top, ClickableList { area, entries })
}

/// How many entries have a line among `lines`; an entry of two lines counts once.
pub(super) fn entries_among(lines: &[Option<usize>]) -> usize {
    let mut entries: Vec<usize> = lines.iter().flatten().copied().collect();
    entries.dedup();
    entries.len()
}

/// The row of `area` `index` rows down from its top.
pub(super) fn row(area: Rect, index: u16) -> Rect {
    Rect {
        y: area.y + index,
        height: 1,
        ..area
    }
}

/// Draws `text` dim at the right end of `row`, a space either side of it, over what is there,
/// with the background of the row's end behind it; returns where it was drawn.
pub(super) fn draw_indicator(frame: &mut Frame, row: Rect, text: &str, base: Style) -> Rect {
    if row.is_empty() {
        return row;
    }
    let text = format!(" {text} ");
    let width = (textwrap::core::display_width(&text) as u16).min(row.width);
    let area = Rect {
        x: row.right() - width,
        width,
        ..row
    };
    if area.is_empty() {
        return area;
    }
    let buffer = frame.buffer_mut();
    let background = buffer[(row.right() - 1, row.y)].bg;
    for x in area.left()..area.right() {
        buffer[(x, row.y)].reset();
    }
    let style = base.patch(theme::text_dimmed()).bg(background);
    buffer.set_stringn(area.x, area.y, text, usize::from(width), style);
    area
}

pub(super) fn section(title: &str) -> Line<'static> {
    Line::from(format!(" {title}")).themed(theme::text_bold())
}

/// How a row of a list is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Look {
    Plain,
    /// The selection: the bar, on the accent.
    Selected,
    /// A marked item, while items are marked: as the selection.
    Marked,
    /// The cursor on an item not marked, while items are marked: on the dimmed accent, the
    /// cursor's bar.
    Cursor,
    /// The cursor on a marked item: on the accent, the cursor's bar.
    MarkedCursor,
}

impl Look {
    /// The look of a row of the Tasks tab: the selection's while no task is marked; while some
    /// are, the marked rows have it, and the cursor is hollow.
    fn of_item(app: &App, row: ItemRow) -> Self {
        let under_cursor = app.items.list.selection.get() == Some(&row);
        if app.items.marked.is_empty() {
            return if under_cursor {
                Look::Selected
            } else {
                Look::Plain
            };
        }
        let marked = row
            .task()
            .is_some_and(|task| app.items.marked.contains(&task));
        match (marked, under_cursor) {
            (true, true) => Look::MarkedCursor,
            (true, false) => Look::Marked,
            (false, true) => Look::Cursor,
            (false, false) => Look::Plain,
        }
    }

    /// The colour behind the row, if any, `accent` being the accent of the selection.
    fn background(self, accent: Color) -> Option<Color> {
        match self {
            Look::Plain => None,
            Look::Selected | Look::Marked | Look::MarkedCursor => Some(accent),
            Look::Cursor => Some(theme::accent_dimmed().into()),
        }
    }
}

/// One row of a list, `width` wide: the selection marker, what it says cut to fit, and `right`
/// flush against the right edge; then the lines under it.
pub(super) struct RowLines {
    look: Look,
    /// The accent of the selection: full while the list has the keys.
    accent: Color,
    width: u16,
}

impl RowLines {
    pub(super) fn new(app: &App, selected: bool, width: u16) -> Self {
        let look = if selected {
            Look::Selected
        } else {
            Look::Plain
        };
        Self::with_look(app, look, width)
    }

    pub(super) fn with_look(app: &App, look: Look, width: u16) -> Self {
        Self {
            look,
            accent: accent(app, KeysAt::List),
            width,
        }
    }

    /// The keys of a row, shown only while it is selected.
    fn keys(&self, keys: &'static str) -> Option<Span<'static>> {
        (self.look == Look::Selected).then(|| themed(keys, theme::key()))
    }

    /// The lines of the row; `more` start right of the marker column, and are cut to fit.
    pub(super) fn lines(
        &self,
        first: Vec<Span<'static>>,
        right: Option<Line<'static>>,
        more: Vec<Line<'static>>,
    ) -> Vec<Line<'static>> {
        let width = usize::from(self.width);
        let right_width = right.as_ref().map_or(0, |right| right.width() + 2);
        let mut spans = vec![self.marker()];
        spans.extend(cut_spans(first, width.saturating_sub(1 + right_width + 1)));
        let used: usize = spans.iter().map(Span::width).sum();
        match right {
            Some(right) => {
                let padding = width.saturating_sub(used + right.width() + 1).max(2);
                spans.push(Span::raw(" ".repeat(padding)));
                spans.extend(right.spans);
                spans.push(Span::raw(" "));
            }
            // Across the whole width, for the background of the selection.
            None => spans.push(Span::raw(" ".repeat(width.saturating_sub(used)))),
        }
        if self.look != Look::Plain {
            spans = under(spans, Style::from(theme::text_bold()));
        }
        let mut lines = vec![Line::from(spans)];
        for line in more {
            let mut spans = vec![self.marker()];
            spans.extend(cut_spans(line.spans, width.saturating_sub(1)));
            let used: usize = spans.iter().map(Span::width).sum();
            spans.push(Span::raw(" ".repeat(width.saturating_sub(used))));
            lines.push(Line::from(under(spans, line.style)));
        }
        if let Some(background) = self.look.background(self.accent) {
            lines = lines.into_iter().map(|line| line.bg(background)).collect();
        }
        lines
    }

    /// The marker column, on every line of the row: the bar of the selection, or of the cursor.
    fn marker(&self) -> Span<'static> {
        match self.look {
            Look::Plain => Span::raw(" "),
            Look::Selected | Look::Marked => selection_bar(self.accent),
            Look::Cursor => cursor_bar(theme::accent_dimmed().into()),
            Look::MarkedCursor => cursor_bar(self.accent),
        }
    }
}

/// The bar of the cursor while items are marked, on `background`: as white as the selection's,
/// and wider, to tell it from the marked rows.
fn cursor_bar(background: Color) -> Span<'static> {
    Span::styled("▌", Style::from(theme::on_accent()).bg(background))
}

/// `spans` with `style` under each but the first, the marker, as the style of their line would
/// be: so the bar of the selection looks the same on every line of a row.
fn under(spans: Vec<Span<'static>>, style: Style) -> Vec<Span<'static>> {
    let mut spans = spans.into_iter();
    let marker = spans.next();
    marker
        .into_iter()
        .chain(spans.map(|span| {
            let style = style.patch(span.style);
            span.style(style)
        }))
        .collect()
}

/// `spans` cut to `room` columns, ending in `…` when anything was cut.
pub(super) fn cut_spans(spans: Vec<Span<'static>>, room: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(Span::width).sum();
    if total <= room {
        return spans;
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for span in spans {
        let left = room.saturating_sub(used + 1);
        if span.width() <= left {
            used += span.width();
            kept.push(span);
            continue;
        }
        let text = prefix_within(&span.content, left);
        kept.push(Span::styled(format!("{}…", text.trim_end()), span.style));
        break;
    }
    kept
}

pub(super) fn item_spans(id: impl HashId, title: &str) -> Vec<Span<'static>> {
    vec![
        themed(format!("#{}", id.short()), theme::id()),
        Span::raw(" "),
        Span::raw(title.to_owned()),
    ]
}

/// The keys that answer a permission request, on its row: allow first, deny last.
pub(super) const ROW_ANSWERS: &str = "a / d";

/// Where `right` starts on the first line of a row drawn with it: flush against the right edge,
/// before the margin.
pub(super) fn right_start(first: &Line, right: &str) -> usize {
    first
        .width()
        .saturating_sub(textwrap::core::display_width(right) + 1)
}

/// `@ #spans from coder`, or `@ bundle #parser from coder` on a bundle, with the key that marks
/// it read, over the first line of the comment.
pub(super) fn mention_lines(mention: &MentionEntry, row: RowLines) -> Vec<Line<'static>> {
    let mut first = vec![themed("@ ", theme::text_dimmed())];
    let id = match &mention.item {
        RowItem::Task(task) => task.id.short(),
        RowItem::Bundle(bundle) => {
            first.push(themed("bundle ", theme::text_dimmed()));
            bundle.id.short()
        }
    };
    first.push(themed(format!("#{id}"), theme::id()));
    first.push(Span::raw(format!(" from {}", mention.by)));
    row.lines(
        first,
        row.keys("M").map(Line::from),
        vec![quote_line(&mention.text, row.width)],
    )
}

/// `#abc123 Add hello`, then where its work is in the merge: `checks running · test (2 of 4), 2m`;
/// at the origin, what its pull request waits for and where it is.
pub(super) fn merging_lines(entry: &MergingEntry, row: RowLines) -> Vec<Line<'static>> {
    let first = vec![
        themed(format!("#{} ", entry.item.id.short()), theme::id()),
        Span::raw(entry.item.title.clone()),
    ];
    let Some(pull_request) = entry.at_origin() else {
        let step = Line::from(format!("  {}", render::merging_label(&entry.merging)))
            .themed(theme::text_dimmed());
        return row.lines(first, None, vec![step]);
    };
    let mut more: Vec<Line<'static>> = pull_request
        .waits_for_label()
        .map(|waits_for| {
            let style = if pull_request.waits_on_you {
                theme::attention()
            } else {
                theme::text_dimmed()
            };
            Line::from(themed(format!("  {waits_for}"), style))
        })
        .into_iter()
        .collect();
    more.push(Line::from(format!("  {}", pull_request.url)).themed(theme::text_dimmed()));
    row.lines(first, row.keys("b").map(Line::from), more)
}

/// The first line of `text` that is not blank, in quotes and cut to fit `width`, dimmed.
fn quote_line(text: &str, width: u16) -> Line<'static> {
    let quote = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let quote = cut_spans(
        vec![Span::raw(format!("\"{quote}\""))],
        usize::from(width).saturating_sub(4),
    );
    let mut more = vec![Span::raw("  ")];
    more.extend(quote);
    Line::from(more).themed(theme::text_dimmed())
}

/// `✎ 2 drafts`: the comments drafted for the review of `item`, marked as in its diff.
fn drafts_note(app: &App, item: TaskId) -> Option<String> {
    let drafts = app.drafts(item).len();
    (drafts > 0).then(|| format!("✎ {}", drafts_label(drafts)))
}

pub(super) fn waiting_lines(app: &App, entry: &InboxEntry, row: RowLines) -> Vec<Line<'static>> {
    match entry {
        InboxEntry::Permission {
            agent, item, what, ..
        } => {
            let mut first = vec![
                themed("? ", theme::attention()),
                themed(agent.clone(), theme::agent()),
            ];
            if let Some(item) = item {
                first.push(Span::raw(" on "));
                first.push(themed(format!("#{}", item.id.short()), theme::id()));
            }
            first.push(Span::raw(" wants: "));
            first.push(Span::raw(what.clone()));
            row.lines(first, row.keys(ROW_ANSWERS).map(Line::from), Vec::new())
        }
        InboxEntry::Blocker { item, by, text, .. } => {
            let mut first = vec![themed("⧗ ", theme::attention())];
            first.push(themed(format!("#{}", item.id.short()), theme::id()));
            first.push(Span::raw(format!(" blocker from {by}")));
            row.lines(
                first,
                row.keys("r").map(Line::from),
                vec![quote_line(text, row.width)],
            )
        }
        InboxEntry::Review {
            item,
            commit,
            stale,
            reason,
        } => {
            let mut first = vec![themed("◎ ", theme::attention())];
            first.push(themed(format!("#{}", item.id.short()), theme::id()));
            first.push(Span::raw(" review"));
            if let Some(commit) = commit {
                first.push(Span::raw(format!(" {}", commit.short())).themed(theme::text_dimmed()));
            }
            first.push(Span::raw(format!("  {}", item.title)));
            let round_limit = match reason {
                PrincipalReviewReason::Step => None,
                PrincipalReviewReason::RoundLimit { rounds } => Some(format!(
                    "  changes requested again after {}, the round limit",
                    wf_core::inbox::round_count(*rounds)
                )),
            };
            let stale = stale.iter().map(|stale| {
                format!(
                    "  stale since {}: it no longer merges",
                    wf_core::inbox::timestamp(stale.since_ms)
                )
            });
            let drafts = drafts_note(app, item.id).map(|drafts| format!("  {drafts}"));
            let more = drafts
                .into_iter()
                .chain(round_limit)
                .chain(stale)
                .map(|text| Line::from(text).themed(theme::text_dimmed()))
                .collect();
            row.lines(first, row.keys("v").map(Line::from), more)
        }
        InboxEntry::Notice { item, kind, what } => {
            let mut first = vec![themed("• ", theme::attention())];
            first.extend(item_spans(item.id, &item.title));
            let more = Line::from(format!("  {kind}: {what}")).themed(theme::text_dimmed());
            row.lines(first, None, vec![more])
        }
        InboxEntry::Draft { item, what } => {
            let mut first = vec![themed("• ", theme::attention())];
            match item {
                RowItem::Task(task) => first.extend(item_spans(task.id, &task.title)),
                RowItem::Bundle(bundle) => {
                    first.push(themed("bundle ", theme::text_dimmed()));
                    first.extend(item_spans(bundle.id, &bundle.title));
                }
            }
            let more = Line::from(format!("  draft: {what}")).themed(theme::text_dimmed());
            row.lines(first, row.keys("M").map(Line::from), vec![more])
        }
        InboxEntry::AtOrigin { item, pull_request } => {
            let mut first = vec![themed("⇡ ", theme::attention())];
            first.extend(item_spans(item.id, &item.title));
            // The URL on a line of its own, so that a narrow list does not cut it.
            let waits_for = pull_request.waits_for_label().unwrap_or("it waits");
            let more = [
                format!("  {waits_for} at the origin"),
                format!("  {}", pull_request.url),
            ]
            .map(|text| Line::from(text).themed(theme::text_dimmed()));
            row.lines(first, row.keys("b").map(Line::from), more.into())
        }
        InboxEntry::MachineFault { title, notice } => fault_lines(title, &notice.what(), row),
        InboxEntry::LostPush { title, what, .. }
        | InboxEntry::UnrelatedTarget { title, what, .. }
        | InboxEntry::MissingTarget { title, what, .. }
        | InboxEntry::RewrittenOrigin { title, what, .. } => fault_lines(title, what, row),
    }
}

fn fault_lines(title: &str, what: &str, row: RowLines) -> Vec<Line<'static>> {
    let first = vec![
        themed("! ", theme::attention()),
        Span::raw(title.to_owned()),
    ];
    let more = Line::from(format!("  {what}")).themed(theme::text_dimmed());
    row.lines(first, None, vec![more])
}

/// How long ago `since` was: `12m`, `3h05m` or `4d 13h`.
pub(super) fn age(since: jiff::Timestamp, now_ms: u64) -> String {
    let since_ms = u64::try_from(since.as_millisecond()).unwrap_or(0);
    duration(now_ms.saturating_sub(since_ms))
}

/// What a session does now, from its transcript.
pub(super) fn activity(app: &App, session: &SessionInfo) -> Option<Line<'static>> {
    if let Place::Elsewhere(device) = &session.place {
        return Some(Line::from(format!("  on {device}")).themed(theme::text_dimmed()));
    }
    let spinner = SPINNER[(app.snapshot.now_ms / 500) as usize % SPINNER.len()];
    let Some(transcript) = app.transcripts.get(&session.id) else {
        // The agent writes its transcript once it starts, after the daemon has made and prepared
        // the session's repository.
        return match session.status {
            SessionStatus::Live => {
                Some(Line::from(format!("  {spinner} setting up")).themed(theme::text_dimmed()))
            }
            SessionStatus::Parked | SessionStatus::Ended { .. } => None,
        };
    };
    let line = match transcript.now() {
        Now::Calling(call) => {
            let waits = match call.asked {
                transcript::Asked::Waiting => " · waits for permission",
                transcript::Asked::Not | transcript::Asked::Answered(_) => "",
            };
            format!("  {spinner} {}{waits}", transcript::call_line(call))
        }
        Now::Writing(text) => format!("  {text}"),
        Now::Thinking => format!("  {spinner} thinking"),
        Now::Background(titles) => {
            format!("  {spinner} {}", transcript::background_line(titles))
        }
        Now::Idle => return None,
    };
    Some(Line::from(line).themed(theme::text_dimmed()))
}

pub(super) fn session_lines(app: &App, session: &SessionInfo, row: RowLines) -> Vec<Line<'static>> {
    let glyph = match session.status {
        SessionStatus::Live => themed("◆ ", theme::live()),
        SessionStatus::Parked => themed("◇ ", theme::live()),
        SessionStatus::Ended { .. } => Span::raw("· ").themed(theme::text_dimmed()),
    };
    let mut first = vec![
        glyph,
        themed(format!("{:<9}", session.agent_name), theme::agent()),
        Span::raw(" "),
    ];
    first.extend(item_spans(session.task, &session.title));
    let mut right = age(session.started, app.snapshot.now_ms);
    if session.status == SessionStatus::Parked {
        right = format!("parked {right}");
    }
    row.lines(
        first,
        Some(with_context(app, session, right)),
        activity(app, session).into_iter().collect(),
    )
}

/// `right`, then how full the session's context is, `· 69k/1M`, when its agent reported it.
pub(super) fn with_context(app: &App, session: &SessionInfo, right: String) -> Line<'static> {
    let mut line = Line::from(Span::raw(right).themed(theme::text_dimmed()));
    if let Some(usage) = app.transcripts.get(&session.id).and_then(Transcript::usage) {
        line.push_span(Span::raw(" · ").themed(theme::text_dimmed()));
        line.push_span(context_span(
            usage,
            format!("{}/{}", text::tokens(usage.used), text::tokens(usage.size)),
        ));
    }
    line
}

/// `Opus 5.5 · 69k of 1M (7%) · $0.42`: the model and the usage when the agent reports them, the
/// cost only when it reports that.
pub(super) fn context_line(
    model: Option<&str>,
    usage: Option<&UsageUpdate>,
) -> Option<Line<'static>> {
    let mut spans = Vec::new();
    if let Some(model) = model {
        spans.push(Span::raw(model.to_owned()).themed(theme::text_dimmed()));
    }
    if let Some(usage) = usage {
        if !spans.is_empty() {
            spans.push(Span::raw(" · ").themed(theme::text_dimmed()));
        }
        let mut text = format!(
            "{} of {} ({}%)",
            text::tokens(usage.used),
            text::tokens(usage.size),
            context_percent(usage)
        );
        if let Some(cost) = &usage.cost {
            text = format!("{text} · {}", text::cost(cost.amount, &cost.currency));
        }
        spans.push(context_span(usage, text));
    }
    (!spans.is_empty()).then(|| Line::from(spans))
}

/// `text` about `usage`: yellow once the context is nearly full, dim before.
pub(super) fn context_span(usage: &UsageUpdate, text: String) -> Span<'static> {
    if context_percent(usage) >= 80 {
        themed(text, theme::attention())
    } else {
        Span::raw(text).themed(theme::text_dimmed())
    }
}

/// How much of the context window is used, in whole percent.
pub(super) fn context_percent(usage: &UsageUpdate) -> u64 {
    (usage.used * 100 + usage.size / 2)
        .checked_div(usage.size)
        .unwrap_or(0)
}

/// The rows of the Now tab under their sections.
pub(super) fn now_lines(app: &App, Size { width, .. }: Size) -> ListText {
    let snapshot = &app.snapshot;
    let selected = app.now.selection.get();
    let mut list = ListText::default();
    if !snapshot.waiting.is_empty() {
        list.push(section("WAITING ON YOU"));
        for entry in &snapshot.waiting {
            let is_selected = selected == Some(&NowRow::Waiting(entry.key()));
            let lines = waiting_lines(app, entry, RowLines::new(app, is_selected, width));
            // The keys of the selected request answer it on a click.
            if is_selected && let Some(request) = entry.request() {
                let start = right_start(&lines[0], ROW_ANSWERS);
                let line = list.lines.len();
                list.buttons.push(ListButton {
                    line,
                    start,
                    width: 1,
                    target: Target::Allow(request),
                });
                list.buttons.push(ListButton {
                    line,
                    start: start + ROW_ANSWERS.len() - 1,
                    width: 1,
                    target: Target::Deny(request),
                });
            }
            list.entry(lines, is_selected);
        }
        list.push(Line::default());
    }
    if !snapshot.mentions.is_empty() {
        list.push(section("MENTIONS"));
        for mention in &snapshot.mentions {
            let is_selected = selected == Some(&NowRow::Mention(mention.comment));
            list.entry(
                mention_lines(mention, RowLines::new(app, is_selected, width)),
                is_selected,
            );
        }
        list.push(Line::default());
    }
    if !snapshot.working.is_empty() {
        list.push(section("WORKING"));
        for session in &snapshot.working {
            let is_selected = selected == Some(&NowRow::Session(session.id));
            list.entry(
                session_lines(app, session, RowLines::new(app, is_selected, width)),
                is_selected,
            );
        }
        list.push(Line::default());
    }
    // The snapshot lists those in the merge of the daemon before those at the origin.
    let (at_origin, checks): (Vec<_>, Vec<_>) = snapshot
        .merging
        .iter()
        .partition(|entry| entry.at_origin().is_some());
    for (title, entries) in [("MERGE CHECKS", checks), ("AT ORIGIN", at_origin)] {
        if entries.is_empty() {
            continue;
        }
        list.push(section(title));
        for entry in entries {
            let is_selected = selected == Some(&NowRow::Merging(entry.item.id));
            list.entry(
                merging_lines(entry, RowLines::new(app, is_selected, width)),
                is_selected,
            );
        }
        list.push(Line::default());
    }
    if !snapshot.awaiting_commits.is_empty() {
        list.push(section("WAITING FOR COMMITS"));
        for line in &snapshot.awaiting_commits {
            list.push(Line::from(format!(" {line}")).themed(theme::text_dimmed()));
        }
        list.push(Line::default());
    }
    if !snapshot.flagged.is_empty() {
        list.push(section("NEEDS ATTENTION"));
        for flag in &snapshot.flagged {
            let is_selected = selected == Some(&NowRow::Flag(flag.clone()));
            let first = vec![themed("! ", theme::warning()), Span::raw(flag.to_string())];
            list.entry(
                RowLines::new(app, is_selected, width).lines(first, None, Vec::new()),
                is_selected,
            );
        }
    }
    if list.lines.is_empty() {
        list.push(
            Line::from(" Nothing waits on you, and no agent is working.")
                .themed(theme::text_dimmed()),
        );
    }
    if !snapshot.devices.is_empty() {
        list.push(Line::default());
        list.push(section("DEVICES"));
        let names = snapshot
            .devices
            .iter()
            .map(|device| textwrap::core::display_width(&device.name))
            .max()
            .unwrap_or(0);
        for device in &snapshot.devices {
            list.push(device_line(device, names, snapshot.now_ms));
        }
    }
    if !snapshot.members.is_empty() {
        list.push(Line::default());
        list.push(section("MEMBERS"));
        let labels = snapshot
            .members
            .iter()
            .map(|member| textwrap::core::display_width(&member.label))
            .max()
            .unwrap_or(0);
        for member in &snapshot.members {
            let padding = labels.saturating_sub(textwrap::core::display_width(&member.label));
            let standing = match &member.standing {
                MemberStanding::Member(role) => role.name().to_string(),
                MemberStanding::Removed(removal) => format!(
                    "removed by {} {} ago",
                    removal.by,
                    age(removal.at, snapshot.now_ms)
                ),
            };
            list.push(Line::from(vec![
                Span::raw(format!(" {}{}  ", member.label, " ".repeat(padding))),
                Span::raw(standing).themed(theme::text_dimmed()),
            ]));
        }
    }
    list
}

/// `vm  seen 3m ago`, or `vm  gone · seen 2h ago` once its lease ran out; the name padded to
/// `names` columns.
fn device_line(device: &DeviceStatus, names: usize, now_ms: u64) -> Line<'static> {
    let seen = |last_seen: Option<jiff::Timestamp>| match last_seen {
        Some(at) => format!("seen {} ago", age(at, now_ms)),
        None => "not heard from since the daemon started".to_string(),
    };
    let padding = names.saturating_sub(textwrap::core::display_width(&device.name));
    let name = Span::raw(format!(" {}{}  ", device.name, " ".repeat(padding)));
    match &device.presence {
        DevicePresence::Gone { last_seen } => Line::from(vec![
            name,
            themed("gone", theme::warning()),
            Span::raw(format!(" · {}", seen(*last_seen))).themed(theme::text_dimmed()),
        ]),
        DevicePresence::There { last_seen } => Line::from(vec![
            name,
            Span::raw(seen(*last_seen)).themed(theme::text_dimmed()),
        ]),
        DevicePresence::Removed { removal, .. } => Line::from(vec![
            name,
            Span::raw(removal.to_string()).themed(theme::text_dimmed()),
        ]),
        DevicePresence::Unknown => Line::from(vec![
            name,
            Span::raw("not known without the daemon").themed(theme::text_dimmed()),
        ]),
        DevicePresence::ThisDevice => Line::from(vec![
            name,
            Span::raw("this device").themed(theme::text_dimmed()),
        ]),
    }
}

/// `by state · sorted by merge · only ready · finished hidden`: how the items are grouped and
/// ordered, and which are left out, wrapped between its parts to `width`. The footer shows the
/// text filter.
pub(super) fn tasks_heading(app: &App, width: u16) -> Vec<Line<'static>> {
    let grouping = match app.items.grouping {
        TaskGrouping::State => "state",
        TaskGrouping::Priority => "priority",
        TaskGrouping::Label => "label",
        TaskGrouping::Readiness => "readiness",
        TaskGrouping::Bundle => "bundle",
    };
    let order = match app.items.order {
        TaskOrder::Priority => "sorted by priority",
        TaskOrder::Created => "sorted by creation",
        TaskOrder::Merged => "sorted by merge",
        TaskOrder::State => "sorted by state",
    };
    let mut parts = vec![format!("by {grouping}"), order.to_owned()];
    if let Some(readiness) = app.items.readiness.name() {
        parts.push(format!("only {readiness}"));
    }
    match app.items.finished {
        FinishedTasks::Shown => {}
        FinishedTasks::Hidden => parts.push("finished hidden".to_owned()),
    }
    if !app.items.marked.is_empty() {
        parts.push(format!("{} marked", app.items.marked.len()));
    }
    // Up to the edge, so that `finished hidden` fits beside the detail in a window 120 wide.
    wrapped_parts(parts, usize::from(width).saturating_sub(1))
}

/// `parts` with ` · ` between them, in as many dimmed lines of `room` columns as they take.
fn wrapped_parts(parts: Vec<String>, room: usize) -> Vec<Line<'static>> {
    let mut lines: Vec<String> = Vec::new();
    for part in parts {
        match lines.last_mut() {
            Some(line) if text::display_width(line) + 3 + text::display_width(&part) <= room => {
                line.push_str(" · ");
                line.push_str(&part);
            }
            Some(_) | None => lines.push(part),
        }
    }
    lines
        .into_iter()
        .map(|line| Line::from(format!(" {line}")).themed(theme::text_dimmed()))
        .collect()
}

/// How wide the title of a bundle is on the row of a task.
const BUNDLE_TITLE_WIDTH: usize = 18;

/// How the rows of tasks name their bundle.
#[derive(Clone, Copy)]
enum BundleName {
    Title,
    Id,
}

impl BundleName {
    /// `Several principals`, cut or filled up to [`BUNDLE_TITLE_WIDTH`], or `#k3f7a2`: as wide
    /// for each bundle.
    fn of(self, bundle: &BundleRefView) -> String {
        match self {
            BundleName::Title => {
                let title = text::cut(&bundle.title, BUNDLE_TITLE_WIDTH);
                let padding = BUNDLE_TITLE_WIDTH.saturating_sub(text::display_width(&title));
                format!("{title}{}", " ".repeat(padding))
            }
            BundleName::Id => format!("#{}", bundle.id.short()),
        }
    }
}

/// Lines up the bundles of the listed tasks: they start at the same place on each row that has
/// one, and the other rows keep no room for them.
#[derive(Clone, Copy)]
struct BundleColumn {
    name: BundleName,
    /// How much is kept for the annotations right of it: as wide as the widest of a listed task
    /// in a bundle.
    annotations: usize,
}

impl BundleColumn {
    /// The column for the tasks of `groups` in a list `width` wide; `None` while bundles are
    /// hidden, while the tasks are grouped by bundle, and when none is in one.
    fn of(app: &App, groups: &[ListedGroup], width: u16) -> Option<Self> {
        if app.items.grouping == TaskGrouping::Bundle {
            return None;
        }
        let name = match app.items.bundles {
            ShownBundles::Hidden => return None,
            ShownBundles::Titles if bundle_titles_fit(width) => BundleName::Title,
            ShownBundles::Titles | ShownBundles::Ids => BundleName::Id,
        };
        let annotations = groups
            .iter()
            .flat_map(|group| &group.tasks)
            .filter(|task| task.bundle.is_some())
            .map(|task| Line::from(annotations(app, task)).width())
            .max()?;
        Some(Self { name, annotations })
    }

    /// `bundle` in the column, and `annotations` flush right in what is kept for them.
    fn spans(self, bundle: &BundleRefView, annotations: Vec<Span<'static>>) -> Vec<Span<'static>> {
        let used: usize = annotations.iter().map(Span::width).sum();
        // Two columns apart, as a title is from its annotations.
        let gap = if self.annotations == 0 { 0 } else { 2 };
        let mut spans = vec![
            Span::raw(self.name.of(bundle)).themed(theme::text_dimmed()),
            Span::raw(" ".repeat(gap + self.annotations - used)),
        ];
        spans.extend(annotations);
        spans
    }
}

fn item_row_lines(
    app: &App,
    item: &TaskSummary,
    indent: &'static str,
    bundle_column: Option<BundleColumn>,
    row: RowLines,
) -> Vec<Line<'static>> {
    let icon = render::item_icon(item.state, item.readiness, item.waiting);
    // Grouped by bundle, the rows say already which tasks are in one.
    let id_style = if item.bundle.is_some() && app.items.grouping != TaskGrouping::Bundle {
        theme::id_bundled()
    } else {
        theme::id()
    };
    let mut first = vec![
        Span::raw(indent),
        themed(
            format!("{icon} "),
            render::item_icon_style(item.state, item.readiness, item.waiting),
        ),
        themed(format!("#{}", item.id.short()), id_style),
        Span::raw(" "),
        Span::raw(item.title.clone()),
    ];
    first.extend(into_target(item.target.as_ref()));
    let mut right = annotations(app, item);
    if let (Some(column), Some(bundle)) = (bundle_column, &item.bundle) {
        right = column.spans(bundle, right);
    }
    let right = (!right.is_empty()).then(|| Line::from(right));
    row.lines(first, right, Vec::new())
}

/// ` → release` after the title of what goes into another target than the policy's.
fn into_target(target: Option<&BranchName>) -> Option<Span<'static>> {
    target.map(|target| Span::raw(format!(" → {target}")).themed(theme::text_dimmed()))
}

/// `✎ 2 drafts blocked 0/5 P2`: what the row of a task says at its right end.
fn annotations(app: &App, item: &TaskSummary) -> Vec<Span<'static>> {
    let mut annotations: Vec<String> = drafts_note(app, item.id).into_iter().collect();
    match item.readiness {
        Some(Readiness::Blocked) => annotations.push("blocked".to_owned()),
        Some(Readiness::Held(held_by)) => annotations.push(held(held_by, item)),
        Some(Readiness::Unstaffed) => annotations.push("unstaffed".to_owned()),
        Some(Readiness::Stranded) => annotations.push("stranded".to_owned()),
        Some(Readiness::Ready | Readiness::Claimed) | None => {}
    }
    if let Some(crate::view::StepsView { done, total }) = item.steps {
        annotations.push(format!("{done}/{total}"));
    }
    // The annotations dim, the priority in its own style, as `wf task list` shows it.
    let mut right = Vec::new();
    if !annotations.is_empty() {
        right.push(Span::raw(annotations.join(" ")).themed(theme::text_dimmed()));
    }
    if let Some(priority) = item.priority {
        if !right.is_empty() {
            right.push(Span::raw(" "));
        }
        right.push(themed(priority.to_string(), theme::priority(priority)));
    }
    right
}

/// `held: bundle draft`, `held: workforce`: what holds a task.
fn held(held_by: HeldBy, item: &TaskSummary) -> String {
    match held_by {
        HeldBy::Bundle(_) => match &item.bundle {
            Some(bundle) => format!("held: bundle {}", bundle.state),
            None => "held: bundle".to_owned(),
        },
        HeldBy::Workforce => "held: workforce".to_owned(),
    }
}

/// How many cells the bar of a bundle's progress has.
const PROGRESS_CELLS: usize = 10;

/// `━━━━━━━───`: the tasks of a bundle by state, in cells coloured by it: what is finished, then
/// what is under way, then what is left as a thin line. Empty without tasks.
fn progress_bar(tasks: &BTreeMap<ShownState, usize>) -> Vec<Span<'static>> {
    let (mut done, mut cancelled, mut merging) = (0, 0, 0);
    let (mut review, mut active, mut left) = (0, 0, 0);
    for (state, count) in tasks {
        match state {
            ShownState::Done => done += count,
            ShownState::Cancelled => cancelled += count,
            ShownState::Merging => merging += count,
            ShownState::Review => review += count,
            ShownState::Active => active += count,
            ShownState::Open | ShownState::Draft => left += count,
        }
    }
    let cells = share_cells([done, cancelled, merging, review, active, left]);
    let looks = [
        ("━", theme::state(ShownState::Done)),
        ("━", theme::state(ShownState::Cancelled)),
        ("━", theme::state(ShownState::Merging)),
        ("━", theme::state(ShownState::Review)),
        ("━", theme::state(ShownState::Active)),
        ("─", theme::text_dimmed()),
    ];
    cells
        .into_iter()
        .zip(looks)
        .filter(|(cells, _)| *cells > 0)
        .map(|(cells, (symbol, style))| themed(symbol.repeat(cells), style))
        .collect()
}

/// Shares [`PROGRESS_CELLS`] out in proportion to `counts`, at least one to each that is not
/// zero. All are zero when `counts` are.
fn share_cells<const PARTS: usize>(counts: [usize; PARTS]) -> [usize; PARTS] {
    const { assert!(PARTS <= PROGRESS_CELLS, "each part can have a cell") };
    let total: usize = counts.iter().sum();
    let mut cells = counts.map(|count| count.min(1));
    if total == 0 {
        return cells;
    }
    // Each further cell goes to the part that is the furthest below its exact share, the last of
    // equals, so that a tie does not look further along than it is.
    for _ in cells.iter().sum()..PROGRESS_CELLS {
        let missing =
            |part: &usize| (counts[*part] * PROGRESS_CELLS) as i64 - (cells[*part] * total) as i64;
        if let Some(part) = (0..PARTS).max_by_key(missing) {
            cells[part] += 1;
        }
    }
    cells
}

/// `○ #k3f7a2 Several principals    open 2/5 ━━━━━━──── P1`: a bundle above its tasks, with its
/// state, how many of its tasks are finished, a bar of their states, and its priority.
pub(super) fn bundle_row_lines(bundle: &BundleSummary, row: RowLines) -> Vec<Line<'static>> {
    let state = theme::bundle_state(bundle.state);
    let mut first = vec![
        themed(
            format!("{} ", render::bundle_state_icon(bundle.state)),
            state,
        ),
        themed(format!("#{}", bundle.id.short()), theme::id()),
        Span::raw(" "),
        Span::raw(bundle.title.clone()).themed(theme::text_bold()),
    ];
    first.extend(into_target(bundle.target.as_ref()));
    let mut right = vec![themed(bundle.state.name(), state)];
    let total = bundle.progress.total();
    if total > 0 {
        let finished = bundle.progress.finished();
        right.push(Span::raw(format!(" {finished}/{total} ")).themed(theme::text_dimmed()));
        right.extend(progress_bar(&bundle.progress.tasks));
    }
    if bundle.archived {
        right.push(Span::raw(" archived").themed(theme::text_dimmed()));
    }
    if let Some(priority) = bundle.priority {
        right.push(Span::raw(" "));
        right.push(themed(priority.to_string(), theme::priority(priority)));
    }
    row.lines(first, Some(Line::from(right)), Vec::new())
}

/// As many lines of the summary of `wf stats` as fit into half of `size`, so that the agents under
/// it stay on screen, and its footnote if it does not fit there too: it goes below the agents.
fn stats_lines(stats: &ProjectStats, size: Size) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let width = Some(usize::from(size.width).saturating_sub(2));
    let room = usize::from(size.height / 2);
    let lines = |text: String| -> Vec<Line<'static>> {
        let mut lines = ansi_text(&text).lines;
        for line in &mut lines {
            line.spans.insert(0, Span::raw(" "));
        }
        lines
    };
    let mut summary = Vec::new();
    for text in render::stats_summary(stats, width) {
        let more = lines(text);
        if summary.len() + more.len() > room {
            break;
        }
        summary.extend(more);
    }
    let footnote = render::stats_footnote(&stats.usage, width).map_or(Vec::new(), lines);
    if summary.len() + footnote.len() <= room {
        summary.extend(footnote);
        (summary, Vec::new())
    } else {
        (summary, footnote)
    }
}

/// `claude-code · opus`
pub(super) fn runs_on(agent: &AgentView) -> String {
    match &agent.model {
        Some(model) => format!("{} · {model}", agent.harness),
        None => agent.harness.clone(),
    }
}

/// `coder  claude-code · opus  2/2 busy`, `1/2 live` while there is room, `0/2 idle`; another
/// member's is `@bob/coder  claude-code · opus  1 live · not here`. Below it, its `figures`, if it
/// had sessions.
fn agent_lines(
    app: &App,
    agent: &AgentInfo,
    figures: Option<String>,
    selected: bool,
    width: u16,
) -> Vec<Line<'static>> {
    let first = vec![
        Span::raw(app.agent_name(&agent.id).to_owned()).themed(theme::text_bold()),
        Span::raw(format!("  {}", runs_on(&agent.view))).themed(theme::text_dimmed()),
    ];
    let live = agent.stats.live;
    let load = match agent.capacity {
        Some(capacity) if live as u32 >= capacity => {
            themed(format!("{live}/{capacity} busy"), theme::live())
        }
        Some(capacity) if live > 0 => themed(format!("{live}/{capacity} live"), theme::live()),
        Some(capacity) => Span::raw(format!("{live}/{capacity} idle")).themed(theme::text_dimmed()),
        None => Span::raw(format!("{live} live · not here")).themed(theme::text_dimmed()),
    };
    let row = RowLines::new(app, selected, width);
    let mut lines = row.lines(first, Some(Line::from(load)), Vec::new());
    // Never on the accent of the selection, which would hide the colors of the bars.
    let plain = RowLines::with_look(app, Look::Plain, width);
    for figures in figures.iter().flat_map(|text| ansi_text(text).lines) {
        lines.extend(plain.lines(figures.spans, None, Vec::new()));
    }
    lines
}

/// A session under its agent: `◆ #k3j1 Parse config lazily  work 12m`.
pub(super) fn agent_session_lines(
    app: &App,
    session: &SessionInfo,
    row: RowLines,
) -> Vec<Line<'static>> {
    let glyph = match session.status {
        SessionStatus::Live => themed("  ◆ ", theme::live()),
        SessionStatus::Parked => themed("  ◇ ", theme::live()),
        SessionStatus::Ended { .. } => Span::raw("  · ").themed(theme::text_dimmed()),
    };
    let mut first = vec![glyph];
    first.extend(item_spans(session.task, &session.title));
    let now_ms = app.snapshot.now_ms;
    let right = match session.status {
        SessionStatus::Live => format!("{} {}", session.role.name(), age(session.started, now_ms)),
        SessionStatus::Parked => format!(
            "{} parked {}",
            session.role.name(),
            age(session.started, now_ms)
        ),
        SessionStatus::Ended { reason, at } => {
            format!("{} {} ago", reason.label(), age(at, now_ms))
        }
    };
    row.lines(first, Some(with_context(app, session, right)), Vec::new())
}

/// The agents with their figures and their sessions, under the summary of `wf stats`.
pub(super) fn agents_lines(app: &App, size: Size) -> ListText {
    let width = size.width;
    let selected = app.agents.selection.get();
    let mut list = ListText::default();
    let (summary, footnote) = stats_lines(&app.snapshot.stats, size);
    for line in summary {
        list.push(line);
    }
    let had_sessions = |agent: &&AgentInfo| agent.stats.sessions > 0;
    let worked: Vec<&AgentStats> = app
        .snapshot
        .agents
        .iter()
        .filter(had_sessions)
        .map(|agent| &agent.stats)
        .collect();
    let mut figures = render::agent_figures(
        &app.snapshot.stats.usage,
        &worked,
        usize::from(width).saturating_sub(2),
    )
    .into_iter();
    for agent in &app.snapshot.agents {
        list.push(Line::default());
        let is_selected = selected == Some(&AgentRow::Agent(agent.id.clone()));
        list.entry(
            agent_lines(
                app,
                agent,
                Some(agent)
                    .filter(had_sessions)
                    .and_then(|_| figures.next()),
                is_selected,
                width,
            ),
            is_selected,
        );
        for session in &agent.sessions {
            let is_selected = selected == Some(&AgentRow::Session(session.id));
            list.entry(
                agent_session_lines(app, session, RowLines::new(app, is_selected, width)),
                is_selected,
            );
        }
    }
    if app.snapshot.agents.is_empty() {
        list.push(
            Line::from(" no agents yet; `wf agent add` defines one").themed(theme::text_dimmed()),
        );
    }
    if !footnote.is_empty() {
        list.push(Line::default());
        for line in footnote {
            list.push(line);
        }
    }
    list
}

/// The tasks in their groups under how they are grouped; by bundle, under the row of their
/// bundle.
pub(super) fn tasks_lines(app: &App, Size { width, .. }: Size) -> ListText {
    let selected = app.items.list.selection.get();
    let mut list = ListText::default();
    for line in tasks_heading(app, width) {
        list.push(line);
    }
    let groups = app.task_groups();
    let nothing_listed = groups.is_empty();
    let bundle_column = BundleColumn::of(app, &groups, width);
    for group in groups {
        list.push(Line::default());
        let indent = match group.heading {
            Heading::Named(name) => {
                list.push(section(&format!("{name} ({})", group.tasks.len())));
                ""
            }
            Heading::Bundle(bundle) => {
                let row = ItemRow::Bundle(bundle.id);
                let look = RowLines::with_look(app, Look::of_item(app, row), width);
                list.entry(bundle_row_lines(bundle, look), selected == Some(&row));
                "  "
            }
        };
        for task in group.tasks {
            let row = ItemRow::Task(task.id);
            let look = RowLines::with_look(app, Look::of_item(app, row), width);
            list.entry(
                item_row_lines(app, task, indent, bundle_column, look),
                selected == Some(&row),
            );
        }
    }
    if nothing_listed {
        let empty = if app.tasks_filtered() {
            " no tasks match"
        } else {
            match app.items.finished {
                FinishedTasks::Shown => " no tasks",
                FinishedTasks::Hidden => " no unfinished tasks",
            }
        };
        list.push(Line::from(empty).themed(theme::text_dimmed()));
    }
    list
}
