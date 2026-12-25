//! The frame around the dashboard: the header, the footer with its key hints, the breadcrumb and the latest event.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use wf_core::id::HashId;
use wf_core::session::Outcome;

use super::lists::{age, cut_spans};
use super::{KeysAt, Themed, accent, ansi_text, highlight, highlight_ends, themed};
use crate::dashboard::app::{App, Scroll, Spot, Status, Tab, Target};
use crate::dashboard::hint::{
    ALLOW, ANSWER, ANSWER_IN_EDITOR, ARCHIVE, BACK, CHANGE, CHANGE_FILTER, CLEAR_FILTER, COMMENT,
    DENY, DIFF, DROP, EDIT, EDIT_MARKED, EDIT_MENU, EXTEND, FILE, FILTER, FOLD, FOLLOW, FULL,
    GROUP, Hint, JUMP_BACK, KEYS, MARK, MARK_OVER, MARK_READ, MOVE, MOVE_MARKED, NEW, NEXT_SESSION,
    OPEN, OPEN_DIFF, OPEN_SESSION, PAGER, PRIORITY, PULL_REQUEST, READINESS, RETRY_MERGE, REVIEW,
    REVIEW_IN_DIFF, SCROLL, SELECT, TASK, UNMARK, UNSELECT, WORK_AT,
};
use crate::dashboard::snapshot::Detail;
use crate::dashboard::snapshot::{InView, InboxEntry, MovedBack, SessionInfo};
use crate::theme;
use crate::view::SessionStatus;

/// Draws `tip` at the right of the latest-event line, `taken` columns of which the latest event
/// fills. A line too narrow for both leaves the tip out: it never covers the event, nor is cut.
pub(super) fn draw_tip(frame: &mut Frame, tip: &str, taken: usize, latest: Rect) {
    // A column off the right edge, as the event keeps one off the left.
    let tip = Line::from(format!("{tip} "));
    // Two columns apart, so the tip does not read as part of the event.
    if taken + 2 + tip.width() > usize::from(latest.width) {
        return;
    }
    frame.render_widget(Paragraph::new(tip).right_aligned(), latest);
}

/// Draws the warning of `moved` at the right of the latest-event line, with how many `others` it
/// stands for, its reason cut to fit; returns it as a button that opens the item.
pub(super) fn draw_warning(
    frame: &mut Frame,
    moved: &MovedBack,
    others: usize,
    latest: Rect,
) -> Spot {
    let name = format!("#{}", moved.item.short());
    let opening = format!("⚠ {name} back to open: ");
    let count = if others > 0 {
        format!(" · {others} more")
    } else {
        String::new()
    };
    // A column off either edge.
    let room = usize::from(latest.width).saturating_sub(2);
    let width = textwrap::core::display_width;
    let reason_room = room.saturating_sub(width(&opening) + width(&count));
    let mut spans = vec![Span::raw(opening)];
    spans.extend(cut_spans(
        vec![Span::raw(moved.reason.clone())],
        reason_room,
    ));
    spans.push(Span::raw(count));
    let line = Line::from(spans).style(theme::attention());
    let line_width = line.width().min(room) as u16;
    let area = Rect {
        x: latest.right().saturating_sub(line_width + 1),
        width: line_width,
        ..latest
    };
    frame.render_widget(Paragraph::new(line), area);
    Spot {
        target: Target::Open {
            detail: Detail::Task(moved.item),
            name,
        },
        area,
    }
}

/// The label of the tab on screen, between ends in the colour behind it, as a highlight has; on a
/// dimmer background while the terminal pane is not focused. Without a colour behind it, the ends
/// are spaces.
pub(super) fn active_tab(label: String, app: &App) -> Vec<Span<'static>> {
    let style = Style::from(if app.terminal_focused {
        theme::tab_active()
    } else {
        theme::tab_active_dimmed()
    });
    let label = Span::styled(label, style);
    match style.bg {
        Some(behind) => {
            let (start, end) = highlight_ends(behind);
            vec![start, label, end]
        }
        None => vec![Span::raw(" "), label, Span::raw(" ")],
    }
}

/// ``⏸ the workforce held by @ada for 2h05m (`wf resume` lifts it): the release is cut``: the holds
/// on the workforce and this device that stand, one after the other.
pub(super) fn held_line(app: &App) -> Line<'static> {
    let now_ms = app.snapshot.now_ms;
    let holds: Vec<String> = app
        .snapshot
        .holds
        .iter()
        .map(|hold| {
            let placed_ms = u64::try_from(hold.since.as_millisecond()).unwrap_or(0);
            let mut text = format!(
                "{} held by {} for {} (`{}` lifts it)",
                hold.scope_name(),
                hold.by,
                crate::text::duration(now_ms.saturating_sub(placed_ms)),
                hold.resume_command()
            );
            if let Some(note) = &hold.note {
                text.push_str(&format!(": {note}"));
            }
            text
        })
        .collect();
    Line::from(format!(" ⏸ {}", holds.join(" · "))).style(theme::warning())
}

/// Draws the name of the project and the tabs; returns where the label of each tab went.
pub(super) fn draw_header(frame: &mut Frame, app: &App, area: Rect) -> Vec<(Tab, Rect)> {
    let mut tabs = Vec::new();
    // Each tab with the column its label starts on and its width, from the left of the tabs.
    let mut labels = Vec::new();
    for tab in Tab::ALL {
        if !tabs.is_empty() {
            tabs.push(Span::raw(" "));
        }
        let label = format!("{} {}", tab.key(), tab.name());
        let label = if tab == app.tab {
            active_tab(label, app)
        } else {
            // A space where the active tab has its ends, so the tabs keep their places.
            vec![Span::raw(format!(" {label} ")).themed(theme::text_dimmed())]
        };
        let start: usize = tabs.iter().map(Span::width).sum();
        let width: usize = label.iter().map(Span::width).sum();
        labels.push((tab, start, width));
        tabs.extend(label);
    }
    let tabs = Line::from(tabs);
    let [name, tabs_area] = Layout::horizontal([
        Constraint::Fill(1),
        Constraint::Length(tabs.width() as u16 + 1),
    ])
    .areas(area);
    let mut spans = vec![
        Span::raw(" "),
        Span::raw(app.snapshot.name.clone()).themed(theme::text_bold()),
    ];
    for target in &app.snapshot.checkout_targets {
        // Agents miss what was never pushed, so that warns; being behind is normal after merges.
        let (mark, style) = if target.warns() {
            ("⚠ ", theme::attention())
        } else {
            ("", theme::text_dimmed())
        };
        let text = format!("{mark}{}: {}", target.brief(), target.command());
        spans.extend([Span::raw("  "), Span::raw(text).themed(style)]);
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), name);
    frame.render_widget(Paragraph::new(tabs), tabs_area);
    labels
        .into_iter()
        .map(|(tab, start, width)| {
            let label = Rect {
                x: tabs_area.x.saturating_add(start as u16),
                width: width as u16,
                ..tabs_area
            };
            // What a narrow window cuts off cannot be clicked.
            (tab, label.intersection(tabs_area))
        })
        .collect()
}

/// `2 live · 1 parked · 14 open · 2 waiting · 1 blocked · 2 devices`, leaving out what is none;
/// `waiting` counts every entry that waits on the principal. A narrow window leaves out the last
/// ones that do not fit in `room` columns.
pub(super) fn counts_line(app: &App, room: u16) -> Line<'static> {
    let counts = app.snapshot.counts;
    let mut parts = vec![format!("{} live", counts.live_sessions)];
    if counts.parked_sessions > 0 {
        parts.push(format!("{} parked", counts.parked_sessions));
    }
    parts.push(format!("{} open", counts.open_items));
    if !app.snapshot.waiting.is_empty() {
        parts.push(format!("{} waiting", app.snapshot.waiting.len()));
    }
    if counts.blocked_items > 0 {
        parts.push(format!("{} blocked", counts.blocked_items));
    }
    if counts.devices > 1 {
        parts.push(format!("{} devices", counts.devices));
    }
    let mut line = format!(" {}", parts.join(SEPARATOR));
    while parts.len() > 1 && textwrap::core::display_width(&line) > usize::from(room) {
        parts.pop();
        line = format!(" {}", parts.join(SEPARATOR));
    }
    Line::from(line).themed(theme::text_dimmed())
}

/// A button `width` columns wide, `start` columns into the line `area`; what a narrow window cuts
/// off cannot be clicked.
pub(super) fn button(area: Rect, start: usize, width: usize, target: Target) -> Spot {
    let button = Rect {
        x: area.x.saturating_add(start as u16),
        width: width as u16,
        ..area
    };
    Spot {
        target,
        area: button.intersection(area),
    }
}

pub(super) fn draw_rule(frame: &mut Frame, area: Rect) {
    let rule = "─".repeat(usize::from(area.width));
    frame.render_widget(Paragraph::new(rule).themed(theme::divider()), area);
}

/// Draws where the detail on screen is: `Now › #k3j1 › ◆ coder/k3j1ab · 12m`. Its last part
/// has the accent, full while the detail has the keys. Returns the parts that go back to a detail opened before, or to the list.
pub(super) fn draw_breadcrumb(frame: &mut Frame, app: &App, area: Rect) -> Vec<Spot> {
    // Each part, with how many of the details opened it goes back to; `None` for an item named
    // only for its session, which was not opened.
    let mut crumbs: Vec<(Vec<Span<'static>>, Option<usize>)> =
        vec![(vec![Span::raw(app.tab.name())], Some(0))];
    let path = app.path();
    for (index, detail) in path.iter().enumerate() {
        let depth = Some(index + 1);
        match detail {
            Detail::Task(item) => {
                crumbs.push((vec![Span::raw(format!("#{}", item.short()))], depth));
            }
            Detail::Bundle(bundle) => {
                crumbs.push((vec![Span::raw(format!("#{}", bundle.short()))], depth));
            }
            Detail::Agent(agent) => {
                crumbs.push((vec![Span::raw(app.agent_name(agent).to_owned())], depth))
            }
            Detail::Flag(flag) => crumbs.push((vec![Span::raw(flag.heading())], depth)),
            Detail::Diff(item) => {
                // A diff is of an item: named, unless the way here went through it.
                let name = format!("#{}", item.short());
                let through_item = path[..index].iter().any(|before| match before {
                    Detail::Task(before)
                    | Detail::Diff(before)
                    | Detail::WorkAt { item: before, .. } => before == item,
                    Detail::Session(session) => app
                        .session_info(*session)
                        .is_some_and(|session| session.task == *item),
                    Detail::Bundle(_) | Detail::Agent(_) | Detail::Flag(_) => false,
                });
                if !through_item {
                    crumbs.push((vec![Span::raw(name)], None));
                }
                crumbs.push((vec![Span::raw("diff")], depth));
            }
            Detail::WorkAt { comment, .. } => {
                crumbs.push((
                    vec![Span::raw(format!("work at {}", comment.short()))],
                    depth,
                ));
            }
            Detail::Session(id) => {
                let Some(session) = app.session_info(*id) else {
                    crumbs.push((vec![Span::raw(id.short())], depth));
                    continue;
                };
                // A session is about an item: named, unless the way here went through it.
                let item = session.task;
                if crumbs
                    .last()
                    .and_then(|(crumb, _)| crumb.first())
                    .map(|span| span.content.as_ref())
                    != Some(format!("#{}", item.short()).as_str())
                {
                    let mut crumb = vec![Span::raw(format!("#{}", item.short()))];
                    // With the detail in its place, the list with its title is not on screen.
                    if !app.shows_both()
                        && let Some(title) = app.task_title(item)
                    {
                        crumb.push(Span::raw(format!(" {title}")));
                    }
                    crumbs.push((crumb, None));
                }
                crumbs.push((session_crumb(app, session), depth));
            }
        }
    }
    let accent = accent(app, KeysAt::Detail);
    let (start_of_last, end_of_last) = highlight_ends(accent);
    let last = crumbs.len() - 1;
    // Only what was opened, below the detail on top, is there to go back to; nothing while the
    // list has the keys, even with a detail kept beside it.
    let opened = if app.list_has_keys() {
        0
    } else {
        app.stack().len()
    };
    let mut spots = Vec::new();
    let mut spans = Vec::new();
    for (index, (crumb, depth)) in crumbs.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" ›").themed(theme::text_dimmed()));
        }
        // The last part has its start of the highlight where the others have a space.
        spans.push(if index == last {
            start_of_last.clone()
        } else {
            Span::raw(" ")
        });
        let start: usize = spans.iter().map(Span::width).sum();
        let width: usize = crumb.iter().map(Span::width).sum();
        if let Some(depth) = depth.filter(|depth| *depth < opened)
            && let Some(name) = crumb.first()
        {
            let button = Rect {
                x: area.x.saturating_add(start as u16),
                width: width as u16,
                ..area
            };
            spots.push(Spot {
                target: Target::Back {
                    depth,
                    name: name.content.trim().to_owned(),
                },
                // What a narrow window cuts off cannot be clicked.
                area: button.intersection(area),
            });
        }
        for span in crumb {
            spans.push(if index == last {
                span.patch_style(Style::from(theme::text_bold()).bg(accent))
            } else {
                span.themed(theme::text_dimmed())
            });
        }
    }
    // A breadcrumb cut short leaves out the end of the highlight, as it does the rest.
    let room = usize::from(area.width);
    let width: usize = spans.iter().map(Span::width).sum();
    let mut spans = cut_spans(spans, room);
    if width < room {
        spans.push(end_of_last);
    }
    let line = Line::from(spans);
    frame.render_widget(Paragraph::new(line), area);
    spots.retain(|spot| !spot.area.is_empty());
    spots
}

/// `◆ coder/k3j1ab · 12m`, `◇ coder/k3j1ab · 12m · parked` or, ended, `✓ coder/k3j1ab · 12m ·
/// submitted` with a mark by its outcome: ✓ handed in or finished, ✗ failed, ⊘ neither.
pub(super) fn session_crumb(app: &App, session: &SessionInfo) -> Vec<Span<'static>> {
    let name = Span::raw(format!(
        "{}/{} · {}",
        session.agent_name,
        session.id.short(),
        age(session.started, app.snapshot.now_ms)
    ));
    match session.status {
        SessionStatus::Live => vec![themed("◆ ", theme::live()), name],
        SessionStatus::Parked => vec![themed("◇ ", theme::live()), name, Span::raw(" · parked")],
        SessionStatus::Ended { reason, .. } => {
            let mark = match reason.outcome() {
                Outcome::Submitted | Outcome::Finished => themed("✓ ", theme::success()),
                Outcome::Failed => themed("✗ ", theme::error()),
                Outcome::Neither => themed("⊘ ", theme::text_dimmed()),
            };
            vec![mark, name, Span::raw(format!(" · {}", reason.label()))]
        }
    }
}

/// The most lines an error takes, and never more than a third of the screen.
const ERROR_LINES: usize = 8;

/// What failed and what to do about it, wrapped to `screen`: what is wrong starts the first line,
/// and each thing more to say a line of its own.
pub(super) fn error_lines(app: &App, screen: Rect) -> Option<Vec<Line<'static>>> {
    let (Status::ActionFailed { error, .. }
    | Status::RefreshFailed(error)
    | Status::TranscriptFailed { error, .. }) = app.status.as_ref()?
    else {
        return None;
    };
    let options = textwrap::Options::new(usize::from(screen.width).max(20))
        .initial_indent(" ")
        .subsequent_indent("   ");
    let lines = format!("error: {error}")
        .lines()
        .enumerate()
        .flat_map(|(index, line)| {
            let line = if index == 0 {
                line.to_owned()
            } else {
                format!("  {line}")
            };
            textwrap::wrap(&line, &options)
                .into_iter()
                .map(|line| Line::from(line.into_owned()).style(theme::error()))
                .collect::<Vec<_>>()
        })
        .take(ERROR_LINES.min(usize::from(screen.height / 3)).max(1))
        .collect();
    Some(lines)
}

/// The latest event, or what the last action did.
pub(super) fn latest_line(app: &App) -> Line<'static> {
    match &app.status {
        Some(Status::Done { what, .. }) => {
            return Line::from(format!(" ✓ {what}")).style(theme::success());
        }
        Some(
            Status::ActionFailed { .. }
            | Status::RefreshFailed(_)
            | Status::TranscriptFailed { .. },
        )
        | None => {}
    }
    match app.log.entries.last() {
        Some(entry) => {
            let first = entry.text().lines().next().unwrap_or_default();
            let text = ansi_text(first);
            let mut spans = vec![Span::raw(" ")];
            spans.extend(
                text.lines
                    .into_iter()
                    .next()
                    .into_iter()
                    .flat_map(|line| line.spans),
            );
            Line::from(spans)
        }
        None => Line::from(" no events yet").themed(theme::text_dimmed()),
    }
}

/// Draws the hints of the keys that work on what is on screen, which a click presses, after the
/// filter of the tab while it has one. Those a narrow window has no room for are left out from the
/// last, and counted before `? keys`, which always shows and lists them all.
pub(super) fn draw_hints(frame: &mut Frame, app: &App, area: Rect) -> Vec<Spot> {
    let hints = hints(app);
    let request = app.subjects().into_iter().find_map(InboxEntry::request);
    let texts: Vec<String> = hints.iter().map(Hint::text).collect();
    // The first `shown` hints and what follows them.
    let parts = |shown: usize| -> Vec<(String, Option<Target>)> {
        let mut parts: Vec<_> = texts
            .iter()
            .zip(&hints)
            .take(shown)
            .map(|(text, hint)| (text.clone(), hint.target(request)))
            .collect();
        if shown < hints.len() {
            parts.push((format!("… {} more", hints.len() - shown), None));
        }
        parts.push((KEYS.text(), KEYS.target(None)));
        parts
    };
    let width = textwrap::core::display_width;
    let line_width = |parts: &[(String, Option<Target>)]| {
        let texts: usize = parts.iter().map(|(text, _)| width(text)).sum();
        1 + texts + width(SEPARATOR) * parts.len().saturating_sub(1)
    };
    let room = usize::from(area.width);
    let mut spans = filter_spans(app, room.saturating_sub(line_width(&parts(0))));
    let filter_width: usize = spans.iter().map(Span::width).sum();
    let parts = (0..=hints.len())
        .rev()
        .map(parts)
        .find(|parts| filter_width + line_width(parts) <= room)
        .unwrap_or_else(|| parts(0));
    let mut spots = Vec::new();
    let mut start = filter_width + 1;
    let mut shown = Vec::new();
    for (text, target) in parts {
        if let Some(target) = target {
            spots.push(button(area, start, width(&text), target));
        }
        start += width(&text) + width(SEPARATOR);
        shown.push(text);
    }
    spans.push(themed(
        format!(" {}", shown.join(SEPARATOR)),
        theme::text_dimmed(),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    spots.retain(|spot| !spot.area.is_empty());
    spots
}

/// The filter of the tab, kept in the footer where it was typed once enter has left it, and how
/// many entries pass it: `/ parse  12 of 48 ·`, or `// parse` for the full text of items, its
/// words cut to fit in `room`. Nothing while the tab isn't filtered.
fn filter_spans(app: &App, room: usize) -> Vec<Span<'static>> {
    let (Some((label, filter)), Some(count)) = (app.tab_filter(), app.filter_count()) else {
        return Vec::new();
    };
    if filter.trim().is_empty() {
        return Vec::new();
    }
    let mut spans = highlight(
        vec![Span::raw(label)],
        Style::from(theme::text_bold()),
        accent(app, KeysAt::Footer),
    );
    let count = format!("{count}");
    let end = SEPARATOR.trim_end();
    let around: usize = spans.iter().map(Span::width).sum::<usize>()
        + textwrap::core::display_width(&count)
        + textwrap::core::display_width(end)
        // The spaces before and after the words.
        + 3;
    let words = crate::text::cut(filter.trim_start(), room.saturating_sub(around));
    spans.push(Span::raw(format!(" {words}  ")));
    spans.push(themed(count, theme::text_bold()));
    spans.push(Span::raw(end.to_owned()));
    spans
}

/// Between two hints.
pub(super) const SEPARATOR: &str = " · ";

/// The keys that work on what is on screen, the most important first: those that answer what
/// waits on the principal, such as `v review`, then those that move, such as `esc back`, then the
/// others. `? keys`, which always works, is not among them.
fn hints(app: &App) -> Vec<Hint> {
    let mut answers: Vec<Hint> = Vec::new();
    for entry in app.subjects() {
        let keys: &[Hint] = match entry {
            InboxEntry::Permission { .. } => &[ALLOW, DENY],
            InboxEntry::Blocker { .. } => &[ANSWER, ANSWER_IN_EDITOR],
            // In the diff, `v` selects lines.
            InboxEntry::Review { .. } if app.diff_has_keys() => &[REVIEW_IN_DIFF],
            InboxEntry::Review { .. } => &[REVIEW, DIFF],
            InboxEntry::AtOrigin { .. } if app.pull_request().is_some() => &[PULL_REQUEST],
            InboxEntry::Draft { .. }
            | InboxEntry::Notice { .. }
            | InboxEntry::MachineFault { .. }
            | InboxEntry::LostPush { .. }
            | InboxEntry::UnrelatedTarget { .. }
            | InboxEntry::MissingTarget { .. }
            | InboxEntry::RewrittenOrigin { .. }
            | InboxEntry::AtOrigin { .. } => &[],
        };
        for key in keys {
            if !answers.contains(key) {
                answers.push(*key);
            }
        }
    }
    if app.marked_tasks().is_empty() && app.failed_merge().is_some() {
        answers.push(RETRY_MERGE);
    }
    let mut acts: Vec<Hint> = Vec::new();
    if app.selected_unread().is_some() {
        acts.push(MARK_READ);
    }
    if app.pull_request().is_some() && !answers.contains(&PULL_REQUEST) {
        acts.push(PULL_REQUEST);
    }
    if app.marked_tasks().is_empty() && app.agent_subject().is_some() {
        acts.extend([EDIT, EDIT_MENU]);
    }
    if app.marked_tasks().is_empty() && app.bundle_subject().is_some() {
        acts.extend([MOVE_MARKED, EDIT_MARKED, COMMENT]);
    }
    // A detail kept while the list has the keys takes none.
    let opened = app.stack().last().filter(|_| !app.list_has_keys());
    let task_session = matches!(
        opened.and_then(|opened| app.in_view_of(&opened.detail)),
        Some(InView::Task {
            session: Some(_),
            ..
        })
    );
    let successor = matches!(
        opened.and_then(|opened| app.in_view_of(&opened.detail)),
        Some(InView::Session {
            successor: Some(_),
            ..
        })
    );
    let navigation: &[Hint] = match (app.tab, opened.map(|opened| &opened.detail)) {
        (_, Some(Detail::Session(_))) if successor => {
            &[BACK, MOVE, FOLD, NEXT_SESSION, TASK, FULL, OPEN_DIFF]
        }
        (_, Some(Detail::Session(_))) => &[BACK, MOVE, FOLD, TASK, FULL, OPEN_DIFF],
        (_, Some(Detail::Diff(_))) => match app.diff_on_top() {
            Some(pane) if pane.selection.is_some() => &[UNSELECT, EXTEND, COMMENT, CHANGE],
            Some(pane) if pane.draft_at_cursor().is_some() => &[BACK, MOVE, EDIT, DROP],
            Some(_) | None => &[BACK, MOVE, SELECT, COMMENT, CHANGE, FILE, FOLD, TASK, PAGER],
        },
        (_, Some(Detail::WorkAt { .. })) => &[BACK, MOVE, FILE, FOLD],
        (_, Some(Detail::Task(_))) if task_session => &[BACK, SCROLL, OPEN_SESSION],
        (_, Some(Detail::Task(_) | Detail::Bundle(_) | Detail::Agent(_) | Detail::Flag(_))) => {
            &[BACK, SCROLL]
        }
        (Tab::Now, None) => &[OPEN, MOVE],
        (Tab::Tasks, None) if !app.marked_tasks().is_empty() => &[
            MARK,
            MARK_OVER,
            MOVE_MARKED,
            PRIORITY,
            EDIT_MARKED,
            ARCHIVE,
            UNMARK,
        ],
        (Tab::Tasks, None) if !app.items.filter.is_empty() => {
            &[OPEN, GROUP, CHANGE_FILTER, CLEAR_FILTER, READINESS]
        }
        (Tab::Tasks, None) => &[OPEN, GROUP, FILTER, READINESS, NEW],
        (Tab::Log, None) if !app.log.filter.is_empty() => &[CHANGE_FILTER, CLEAR_FILTER],
        (Tab::Log, None) => &[FILTER, SCROLL],
        (Tab::Agents, None) => &[OPEN, MOVE, NEW],
    };
    // What follows what is added, once scrolled away from its end.
    let followed = match (app.tab, opened) {
        (_, Some(opened)) => match opened.detail {
            Detail::Session(_) => Some(opened.scroll),
            Detail::Task(_)
            | Detail::Bundle(_)
            | Detail::Agent(_)
            | Detail::Flag(_)
            | Detail::Diff(_)
            | Detail::WorkAt { .. } => None,
        },
        (Tab::Log, None) => Some(app.log.scroll),
        (Tab::Now | Tab::Tasks | Tab::Agents, None) => None,
    };
    let mut hints = answers;
    hints.extend(navigation);
    if let Some(Scroll::At(_)) = followed {
        hints.push(FOLLOW);
    }
    if !app.jumped_from().is_empty() {
        hints.push(JUMP_BACK);
    }
    hints.extend(acts);
    if let Some(Detail::Task(_)) = opened.map(|opened| &opened.detail) {
        hints.push(WORK_AT);
    }
    hints
}
