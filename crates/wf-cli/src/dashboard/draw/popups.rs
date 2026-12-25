//! What is drawn over the body: the choice, the keys and the prompts.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use tui_input::Input;
use wf_core::id::{HashId, TaskId};
use wf_core::search::SearchedText;
use wf_core::shown::ShownState;

use super::chrome::SEPARATOR;
use super::{KeysAt, Themed, accent, clear, draw_position, highlight, themed};
use crate::dashboard::app::{
    App, Choice, DrawnOptions, Found, HeldBy, ModelInput, ModelRow, Models, OWN_CHOICE, Prompt,
    Scroll, Set, SetInput, Starter, Tab, Written, tasks_filter,
};
use crate::dashboard::hint::HELP;
use crate::render;
use crate::theme;

/// A list to pick from, at the bottom of the body, with the option picked in `accent`. Returns
/// where its options are.
pub(super) fn draw_choice(
    frame: &mut Frame,
    choice: &Choice,
    accent: Color,
    body: Rect,
    base: Style,
) -> DrawnOptions {
    let short = |item: &TaskId| item.short();
    let (title, options): (String, Vec<String>) = match choice {
        Choice::Start { item, starters, .. } => (
            format!(" start #{} ", item.short()),
            starters
                .iter()
                .map(|starter| match starter {
                    Starter::Dispatcher => "release: open it for the dispatcher".to_string(),
                    Starter::Agent(agent) => agent.to_string(),
                })
                .collect(),
        ),
        Choice::State { items, states, .. } => (
            format!(" move {} to ", named(items)),
            states
                .iter()
                .map(|state| {
                    format!(
                        "{} {state}",
                        render::state_icon(ShownState::new(*state, None))
                    )
                })
                .collect(),
        ),
        Choice::Field { items, fields, .. } => (
            format!(" edit {} ", named(items)),
            menu(fields.iter().map(|(field, value)| (field.name(), value))),
        ),
        Choice::BundleField { bundle, fields, .. } => (
            format!(" edit #{} ", bundle.short()),
            menu(fields.iter().map(|(field, value)| (field.name(), value))),
        ),
        Choice::Priority {
            items, priorities, ..
        } => (
            format!(" priority of {} ", named(items)),
            priority_options(priorities),
        ),
        Choice::BundlePriority {
            bundle, priorities, ..
        } => (
            format!(" priority of #{} ", bundle.short()),
            priority_options(priorities),
        ),
        Choice::BundleState { bundle, states, .. } => (
            format!(" move #{} to ", bundle.short()),
            states
                .iter()
                .map(|state| format!("{} {state}", render::bundle_state_icon(*state)))
                .collect(),
        ),
        Choice::Bundle { items, bundles, .. } => (
            format!(" bundle of {} ", named(items)),
            bundles
                .iter()
                .map(|bundle| match bundle {
                    Some(bundle) => format!(
                        "{} #{} {}",
                        render::bundle_state_icon(bundle.state),
                        bundle.id.short(),
                        bundle.title
                    ),
                    None => "none".to_owned(),
                })
                .collect(),
        ),
        Choice::Review {
            items,
            levels,
            default,
            ..
        } => (
            format!(" review of {} ", named(items)),
            levels_or_default(levels, default),
        ),
        Choice::Recovery {
            items,
            levels,
            default,
            ..
        } => (
            format!(" recovery of {} ", named(items)),
            levels_or_default(levels, default),
        ),
        Choice::AgentField { agent, fields, .. } => (
            format!(" edit {} ", agent.name),
            menu(fields.iter().map(|(field, value)| (field.name(), value))),
        ),
        Choice::AgentEdit {
            agent,
            field,
            edits,
            ..
        } => (
            format!(" {} of {} ", field.name(), agent.name),
            edits.iter().map(|(_, value)| value.clone()).collect(),
        ),
        Choice::SessionsHere { agent, options, .. } => (
            format!(" sessions of {} on this device ", agent.name),
            options.iter().map(|(_, option)| option.clone()).collect(),
        ),
        Choice::WorkAt { item, comments, .. } => (
            format!(" the work of #{} at ", short(item)),
            comments.iter().map(|(_, label)| label.clone()).collect(),
        ),
    };
    let lines: Vec<Line> = options
        .into_iter()
        .enumerate()
        .map(|(index, option)| option_line(option, index == choice.index(), accent))
        .collect();
    draw_popup(frame, title, lines, choice.index(), Vec::new(), body, base)
}

/// The options of an edit menu, numbered, each field with what it is now.
fn menu<'a>(fields: impl Iterator<Item = (&'static str, &'a String)> + Clone) -> Vec<String> {
    let width = fields
        .clone()
        .map(|(name, _)| name.chars().count())
        .max()
        .unwrap_or_default();
    fields
        .enumerate()
        .map(|(index, (name, value))| format!("{}  {name:<width$}  {value}", index + 1))
        .collect()
}

/// The priorities of a choice, `None` as `none`.
fn priority_options(priorities: &[Option<wf_core::item::Priority>]) -> Vec<String> {
    priorities
        .iter()
        .map(|priority| priority.map_or_else(|| "none".to_owned(), |p| p.to_string()))
        .collect()
}

/// `#abc` for one item, `3 items` for more.
fn named(items: &[TaskId]) -> String {
    match items {
        [item] => format!("#{}", item.short()),
        items => format!("{} items", items.len()),
    }
}

/// The levels of a choice, `None` as `default`, the policy's for tasks.
fn levels_or_default<T: std::fmt::Display>(levels: &[Option<T>], default: &T) -> Vec<String> {
    levels
        .iter()
        .map(|level| match level {
            Some(level) => level.to_string(),
            None => format!("the policy's: {default}"),
        })
        .collect()
}

/// An option of a list to pick from, in `accent` when it is the selected one.
fn option_line(option: impl Into<Span<'static>>, selected: bool, accent: Color) -> Line<'static> {
    let option = option.into();
    if selected {
        Line::from(highlight(
            vec![option],
            Style::from(theme::text_bold()),
            accent,
        ))
    } else {
        Line::from(vec![Span::raw(" "), option])
    }
}

/// The input for a set: the values found, marked `[x]` when the item is to have them, and the
/// searched text as the one to create when no value is it. Returns where its rows are.
pub(super) fn draw_set(
    frame: &mut Frame,
    input: &SetInput,
    accent: Color,
    body: Rect,
    base: Style,
) -> DrawnOptions {
    let mut lines: Vec<Line> = input
        .found()
        .into_iter()
        .enumerate()
        .map(|(index, found)| {
            let (row, value) = match found {
                Found::Member(member) => {
                    let member = &input.members[member];
                    let mark = match member.wanted {
                        HeldBy::All => "[x]",
                        HeldBy::Some => "[-]",
                        HeldBy::None => "[ ]",
                    };
                    (format!("{mark} {}", member.value), member.value.as_str())
                }
                Found::New(value) => (format!("+ create \"{value}\""), value),
            };
            let mut line = option_line(row, index == input.index, accent);
            if input.set.is_unmet(value) {
                line.push_span(themed(
                    "  no agent that takes work has it",
                    theme::warning(),
                ));
            }
            line
        })
        .collect();
    if lines.is_empty() {
        let none = match &input.set {
            Set::Labels { .. } | Set::Requires { .. } | Set::Capabilities { .. } => {
                " none yet: type one"
            }
            Set::Roles { .. } => " there is no such role",
        };
        lines.push(Line::from(none).themed(theme::text_dimmed()));
    }
    let of = match &input.set {
        Set::Labels { items } | Set::Requires { items, .. } => named(items),
        Set::Roles { agent } | Set::Capabilities { agent } => agent.name.to_string(),
    };
    let title = format!(" {} of {of} ", input.set.name());
    draw_popup(frame, title, lines, input.index, Vec::new(), body, base)
}

/// The input for the model of an agent: the models found among those its harness offers, and under
/// them what became of asking for them when there are none. Returns where its rows are.
pub(super) fn draw_models(
    frame: &mut Frame,
    input: &ModelInput,
    models: Option<&Models>,
    accent: Color,
    body: Rect,
    base: Style,
) -> DrawnOptions {
    let rows = input.found(models);
    let width = rows
        .iter()
        .map(|row| match row {
            ModelRow::Offered(model) => textwrap::core::display_width(&model.value),
            ModelRow::OwnChoice { .. } | ModelRow::Current(_) | ModelRow::Typed(_) => 0,
        })
        .max()
        .unwrap_or_default();
    let lines = rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let text = match row {
                ModelRow::OwnChoice { now: Some(now) } => format!("{OWN_CHOICE}, now {now}"),
                ModelRow::OwnChoice { now: None } => OWN_CHOICE.to_owned(),
                ModelRow::Current(model) => (*model).to_owned(),
                ModelRow::Offered(model) => format!("{:<width$}  {}", model.value, model.name),
                ModelRow::Typed(text) => format!("the name as typed: \"{text}\""),
            };
            option_line(text, index == input.index, accent)
        })
        .collect();
    let harness = &input.harness;
    let (note, role) = match models {
        Some(Models::Asked) | None => (
            format!("asking {harness} for its models; a name can be typed meanwhile"),
            theme::text_dimmed(),
        ),
        Some(Models::Failed(why)) => (
            format!("type a name, as {harness} did not tell its models: {why}"),
            theme::warning(),
        ),
        Some(Models::Offered(offered)) if offered.is_empty() => (
            format!("type a name, as {harness} offers no models to choose from"),
            theme::text_dimmed(),
        ),
        Some(Models::Offered(_)) => (String::new(), theme::text_dimmed()),
    };
    let room = usize::from(body.width.saturating_sub(8)).clamp(1, 80);
    let notes = textwrap::wrap(&note, room)
        .into_iter()
        .filter(|line| !line.is_empty())
        .take(4)
        .map(|line| Line::from(format!(" {line}")).themed(role))
        .collect();
    let title = format!(" model of {} ", input.agent.name);
    draw_popup(frame, title, lines, input.index, notes, body, base)
}

/// Draws the options `lines` in a box at the bottom of the body, under `title`, and `notes` under
/// them. Of more options than fit, those up to the `selected` one show. Returns where they are.
fn draw_popup(
    frame: &mut Frame,
    title: String,
    mut lines: Vec<Line<'static>>,
    selected: usize,
    notes: Vec<Line<'static>>,
    body: Rect,
    base: Style,
) -> DrawnOptions {
    let height = ((lines.len() + notes.len()) as u16 + 2).min(body.height);
    let width = lines
        .iter()
        .chain(&notes)
        .map(Line::width)
        .chain([title.chars().count()])
        .max()
        .unwrap_or_default() as u16
        + 4;
    let area = Rect {
        x: body.x + 1,
        y: body.y + body.height - height,
        width: width.min(body.width.saturating_sub(1)),
        height,
    };
    clear(frame, area, base);
    let block = Block::bordered()
        .border_style(Style::from(theme::divider()))
        .title(title);
    let inner = block.inner(area);
    // The notes keep their room, unless that leaves none for an option.
    let rows = usize::from(inner.height).saturating_sub(notes.len()).max(1);
    let first = (selected + 1).saturating_sub(rows);
    let mut shown: Vec<Line> = lines.drain(first.min(lines.len())..).take(rows).collect();
    let options = Rect {
        height: inner.height.min(shown.len() as u16),
        ..inner
    };
    shown.extend(notes);
    frame.render_widget(Paragraph::new(shown).block(block), area);
    DrawnOptions {
        area: options,
        first,
    }
}

/// Draws the keys at `scroll`, under their title in `accent`: in sections by where they work,
/// in two columns when they fit side by side, the general keys at the top of the first, and in
/// one otherwise. Returns the scroll kept to what is there.
pub(super) fn draw_keys(
    frame: &mut Frame,
    accent: Color,
    scroll: Scroll,
    body: Rect,
    base: Style,
) -> Scroll {
    let sections: Vec<Vec<Line>> = HELP
        .iter()
        .map(|section| {
            let mut lines = vec![Line::from(themed(
                format!(" {}", section.title),
                theme::text_bold(),
            ))];
            lines.extend(section.hints.iter().map(|hint| {
                Line::from(vec![
                    themed(format!(" {:<12}", hint.label), theme::key()),
                    Span::raw(hint.what),
                ])
            }));
            lines
        })
        .collect();
    // Two columns when, divided where they are about as tall, they fit beside the borders.
    let (left, right) = sections.split_at(balanced_split(&sections));
    let left = stacked(left);
    let right = stacked(right);
    let room = body.width.saturating_sub(4);
    let columns = if column_width(&left) + column_width(&right) <= room {
        vec![left, right]
    } else {
        vec![stacked(&sections)]
    };
    let widths: Vec<u16> = columns.iter().map(|lines| column_width(lines)).collect();
    let rows = columns.iter().map(Vec::len).max().unwrap_or_default();
    let area = Rect {
        x: body.x + 1,
        y: body.y,
        width: (widths.iter().sum::<u16>() + 2).min(body.width.saturating_sub(2)),
        height: (rows as u16 + 2).min(body.height),
    };
    // The title is drawn over the border, and without this would take on its dim.
    let undimmed = Style::new().remove_modifier(Modifier::DIM);
    let mut title = vec![themed("─", theme::divider())];
    title.extend(
        highlight(
            vec![Span::raw("keys")],
            Style::from(theme::text_bold()),
            accent,
        )
        .into_iter()
        .map(|span| {
            let style = undimmed.patch(span.style);
            span.style(style)
        }),
    );
    clear(frame, area, base);
    let block = Block::bordered()
        .border_style(Style::from(theme::divider()))
        .title(Line::from(title));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let height = usize::from(inner.height);
    let last_top = rows.saturating_sub(height);
    let scroll = scroll.within(last_top);
    let mut x = inner.x;
    for (lines, width) in columns.into_iter().zip(widths) {
        let column = Rect {
            x,
            width: width.min(inner.right().saturating_sub(x)),
            ..inner
        };
        let shown: Vec<Line> = lines.into_iter().skip(scroll.top()).take(height).collect();
        frame.render_widget(Paragraph::new(shown), column);
        x = x.saturating_add(width);
    }
    // Where the keys are scrolled to, on the bottom border.
    let bottom = Rect {
        x: area.x + 1,
        y: area.bottom().saturating_sub(1),
        width: area.width.saturating_sub(2),
        height: 1,
    };
    draw_position(frame, bottom, scroll.top(), last_top, base);
    scroll
}

/// How many of `sections` go in the first of two columns, so that the taller of the two is as
/// short as it can be.
fn balanced_split(sections: &[Vec<Line>]) -> usize {
    (1..sections.len())
        .min_by_key(|&split| {
            let (left, right) = sections.split_at(split);
            stacked_height(left).max(stacked_height(right))
        })
        .unwrap_or(sections.len())
}

/// The lines of `sections` one after the other, a blank line between two.
fn stacked(sections: &[Vec<Line<'static>>]) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for section in sections {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.extend(section.iter().cloned());
    }
    lines
}

/// How many lines `sections` take one after the other.
fn stacked_height(sections: &[Vec<Line>]) -> usize {
    sections.iter().map(Vec::len).sum::<usize>() + sections.len().saturating_sub(1)
}

/// A column as wide as its longest line, and a space before the next or the border.
fn column_width(lines: &[Line]) -> u16 {
    lines.iter().map(Line::width).max().unwrap_or_default() as u16 + 1
}

/// The line the footer asks for, with the cursor in it.
pub(super) fn draw_prompt(frame: &mut Frame, app: &App, prompt: &Prompt, area: Rect) {
    // The label of what is asked has the accent; a question answered with keys has it on the
    // whole line.
    // The set and model inputs have the keys in their list, which the label goes with.
    let accent = accent(
        app,
        match prompt {
            Prompt::Set(_) | Prompt::Model(_) => KeysAt::Choice,
            Prompt::Filter { .. }
            | Prompt::Answer { .. }
            | Prompt::Verdict { .. }
            | Prompt::Comment { .. }
            | Prompt::LineComment { .. }
            | Prompt::Choose(_)
            | Prompt::Stop { .. }
            | Prompt::Quit
            | Prompt::Keys { .. } => KeysAt::Footer,
        },
    );
    let question = |text: String| {
        Line::from(Span::styled(
            text,
            Style::from(theme::text_bold()).bg(accent),
        ))
    };
    // What the filter searches as it is typed, and how many entries pass it.
    let searched: &[&str] = match app.tab {
        Tab::Tasks => match tasks_filter(&app.items.filter).0 {
            SearchedText::Title => &["titles and ids", "// full text"],
            SearchedText::FullText => &["full text"],
        },
        Tab::Log | Tab::Now | Tab::Agents => &[],
    };
    let count = app.filter_count().map(|count| count.to_string());
    let filter_hints: Vec<&str> = count
        .as_deref()
        .into_iter()
        .chain(searched.iter().copied())
        .collect();
    // The hints, the most important first.
    let (label, input, hints): (String, &Input, &[&str]) = match prompt {
        Prompt::Filter { input, .. } => ("/".to_owned(), input, &filter_hints),
        Prompt::Comment { item, input } => (
            format!("comment on #{}:", item.short()),
            input,
            &["enter post", "esc cancel", "ctrl+g editor"],
        ),
        Prompt::LineComment {
            kind,
            lines,
            then,
            input,
            ..
        } => (
            format!("{} on {}:", kind.label(), lines.location()),
            input,
            match then {
                Written::Post => &["enter post", "esc cancel", "ctrl+g editor"],
                Written::Draft { .. } => {
                    &["enter keep for the review", "esc cancel", "ctrl+g editor"]
                }
            },
        ),
        Prompt::Stop { session, input } => {
            let agent = app
                .snapshot
                .working
                .iter()
                .find(|working| working.id == *session)
                .map_or_else(String::new, |working| {
                    format!(" {} on #{}", working.agent_name, working.item.short())
                });
            (
                format!("stop{agent}, because:"),
                input,
                &["enter stop, with or without a reason", "esc cancel"],
            )
        }
        Prompt::Quit => {
            let unsent = app.unsent_work().unwrap_or_default();
            let mut line = question(format!(" quit and drop {unsent}? "));
            line.extend(answer_keys(&["y/n"]));
            draw_question(frame, app, line, area);
            return;
        }
        Prompt::Set(input) => (
            format!("{}:", input.set.name()),
            &input.search,
            &["enter mark, if empty apply", "esc cancel", "↑/↓ move"],
        ),
        Prompt::Model(input) => (
            "model:".to_owned(),
            &input.search,
            &["enter pick", "esc cancel", "↑/↓ move"],
        ),
        Prompt::Choose(_) | Prompt::Keys { .. } => return,
        Prompt::Answer { blocker, input, .. } => (
            format!("⧗ {} answer:", blocker.short()),
            input,
            &["enter resolve", "esc cancel", "ctrl+g editor"],
        ),
        Prompt::Verdict { item } => {
            let drafts = match app.drafts(*item).len() {
                0 => String::new(),
                1 => " with 1 comment on lines".to_owned(),
                count => format!(" with {count} comments on lines"),
            };
            let mut line = question(format!(" ◎ #{}{drafts}: ", item.short()));
            line.extend(answer_keys(&["a approve", "r changes", "D diff", "esc"]));
            draw_question(frame, app, line, area);
            return;
        }
    };
    // The label between its ends, and a space before what is typed.
    let mut label = highlight(
        vec![Span::raw(label)],
        Style::from(theme::text_bold()),
        accent,
    );
    label.push(Span::raw(" "));
    let label_width: usize = label.iter().map(Span::width).sum();
    // The hints keep to the right of the room to type.
    let hint = fitting_hints(
        hints,
        usize::from(area.width).saturating_sub(label_width + 16),
    );
    let area = if let Some(hint) = hint {
        let hint_width = textwrap::core::display_width(&hint) as u16;
        let [typed, hint_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(hint_width)]).areas(area);
        frame.render_widget(
            Paragraph::new(Line::from(hint).themed(theme::text_dimmed())),
            hint_area,
        );
        typed
    } else {
        area
    };
    let width = usize::from(area.width).saturating_sub(label_width + 1);
    let (typed, cursor) = visible_input(input, width);
    label.push(Span::raw(typed));
    let line = Line::from(label);
    frame.render_widget(Paragraph::new(line), area);
    frame.set_cursor_position((area.x + label_width as u16 + cursor, area.y));
}

/// `hints` on one line with a space after it, as many from the first as fit in `room` columns, with
/// `…` after them for those left out; `None` when not even the first fits.
fn fitting_hints(hints: &[&str], room: usize) -> Option<String> {
    (1..=hints.len()).rev().find_map(|shown| {
        let mut parts = hints[..shown].to_vec();
        if shown < hints.len() {
            parts.push("…");
        }
        let line = format!("{} ", parts.join(SEPARATOR));
        (textwrap::core::display_width(&line) <= room).then_some(line)
    })
}

/// What of the typed text shows in `width` cells, and the cell the cursor is in. `tui-input`
/// scrolls in terminal cells, so the text is skipped by width, and the cursor moves by the cells
/// actually skipped. The line breaks of a text written in `$EDITOR` show as `↵`.
pub(super) fn visible_input(input: &Input, width: usize) -> (String, u16) {
    let scroll = input.visual_scroll(width);
    let mut skipped = 0;
    let mut characters = input.value().chars();
    let mut rest = characters.clone();
    while skipped < scroll {
        let Some(character) = characters.next() else {
            break;
        };
        skipped += textwrap::core::display_width(character.encode_utf8(&mut [0; 4]));
        rest = characters.clone();
    }
    (
        rest.map(|character| if character == '\n' { '↵' } else { character })
            .collect(),
        input.visual_cursor().saturating_sub(skipped) as u16,
    )
}

/// Draws a question answered with keys: the accent covers the whole line, so the keys read as
/// part of it.
pub(super) fn draw_question(frame: &mut Frame, app: &App, line: Line, area: Rect) {
    let style = Style::new().bg(accent(app, KeysAt::Footer));
    frame.render_widget(Paragraph::new(line).style(style), area);
}

/// The `keys` that answer a question, each a key and what it does: the key in bold, the words in
/// normal weight.
pub(super) fn answer_keys(keys: &[&'static str]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, hint) in keys.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(SEPARATOR));
        }
        let (key, what) = hint.split_once(' ').unwrap_or((hint, ""));
        spans.push(themed(key, theme::on_accent().bold()));
        if !what.is_empty() {
            spans.push(Span::raw(format!(" {what}")));
        }
    }
    spans
}
