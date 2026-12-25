//! What the work took and used: the counts line of an item, and `wf stats`.

use anstyle::Style;
use comfy_table::{CellAlignment, ContentArrangement, Table};

use super::item::state_icon;
use super::table::table;
use super::text::*;
use crate::theme;
use crate::view::*;
use wf_core::stats::{CheckStats, ItemStats, ItemTime, ProjectStats, TimeStats, UsageStats};

const NOTHING_WORKED_ON: &str = "no items were worked on\n";

/// The columns the label of a line of the summary takes, its indent included.
const LABEL_WIDTH: usize = 14;
const TIME_BAR_WIDTH: usize = 24;
const SHARE_BAR_WIDTH: usize = 26;
const AGENT_TIME_BAR_WIDTH: usize = 12;

/// `wf stats`: how this week went and what all sessions used, then a line with bars for each
/// agent, on one screen.
pub fn stats(view: &StatsView) -> String {
    stats_for(view, terminal_width())
}

/// [`stats`] for a terminal `width` columns wide, or with every line whole.
fn stats_for(view: &StatsView, width: Option<usize>) -> String {
    if view.items.is_empty() {
        return NOTHING_WORKED_ON.to_string();
    }
    let usage = &view.workforce.usage;
    let continued = " ".repeat(LABEL_WIDTH);
    let mut out = String::new();
    for (label, text) in [
        ("this week", Some(week_summary(&view.workforce))),
        ("quality", quality_summary(&view.workforce)),
        ("used", Some(used_summary(usage))),
        ("time", time_summary(usage)),
        ("commands", top_commands(&usage.time.by_command)),
    ] {
        if let Some(text) = text {
            let label = format!("  {label:<room$}", room = LABEL_WIDTH - 2);
            let line = format!("{}{text}", paint(theme::text_dimmed(), label));
            out.push_str(&format!("{}\n", fill(&line, width, &continued)));
        }
    }
    out.push('\n');
    for line in agent_lines(view, width) {
        out.push_str(&format!("{line}\n"));
    }
    let more = "  wf stats agents · wf stats items for the full tables";
    let more = paint(theme::text_dimmed(), more);
    out.push_str(&format!("\n{}\n", fill(&more, width, "  ")));
    out.push_str(&footnote(usage, width));
    out
}

/// `wf stats agents`: every figure of each agent, in the order of the summary.
pub fn agent_stats(view: &StatsView) -> String {
    agent_stats_for(view, terminal_width())
}

fn agent_stats_for(view: &StatsView, width: Option<usize>) -> String {
    if view.agents.is_empty() {
        return NOTHING_WORKED_ON.to_string();
    }
    let agents = AgentOrder::of(&view.workforce.usage).sorted(&view.agents);
    let figures = |figure: fn(&AgentStatsView) -> Figure| {
        column(agents.iter().map(|agent| figure(agent)).collect())
    };
    let names = agents.iter().map(|agent| agent.agent.clone()).collect();
    let columns = [
        figures(|agent| sessions_figure(agent.stats.sessions, &agent.stats.usage)),
        figures(|agent| failed_figure(agent.stats.failed as u64)),
        figures(|agent| tokens_figure(&agent.stats.usage)),
        figures(|agent| cost_figure(&agent.stats.usage)),
        figures(|agent| turn_time_figure(&agent.stats.usage)),
        figures(|agent| model_time_figure(&agent.stats.usage)),
        figures(|agent| tool_time_figure(&agent.stats.usage)),
        figures(|agent| tool_calls_figure(&agent.stats.usage)),
        figures(|agent| failed_tool_calls_figure(&agent.stats.usage)),
    ];
    let table = figures_table(
        &[
            "AGENT",
            "SESSIONS",
            "FAILED",
            "TOKENS",
            "COST",
            "IN\nTURNS",
            "MODEL",
            "TOOLS",
            "TOOL\nCALLS",
            "FAILED\nCALLS",
        ],
        &columns,
        TextColumn::First(names),
        width,
    );
    format!("{table}\n{}", footnote(&view.workforce.usage, width))
}

/// `wf stats items`: every item that had sessions, in the order of the view.
pub fn item_stats_table(view: &StatsView) -> String {
    item_stats_table_for(view, terminal_width())
}

fn item_stats_table_for(view: &StatsView, width: Option<usize>) -> String {
    if view.items.is_empty() {
        return NOTHING_WORKED_ON.to_string();
    }
    let figures =
        |figure: fn(&ItemStatsView) -> Figure| column(view.items.iter().map(figure).collect());
    let columns = [
        view.items
            .iter()
            .map(|item| {
                let state = item.item.state;
                let icon = paint(theme::state(state), state_icon(state));
                format!("{icon} {}", id_label(item.item.id))
            })
            .collect(),
        figures(|item| sessions_figure(item.stats.sessions, &item.stats.usage)),
        figures(|item| Figure::plain(item.stats.submissions)),
        figures(|item| Figure::plain(item.stats.change_requests)),
        figures(|item| match item.stats.lead_ms {
            Some(lead) => Figure::new(Style::new(), crate::text::duration(lead)),
            None => Figure::unknown(),
        }),
        figures(|item| tokens_figure(&item.stats.usage)),
        figures(|item| cost_figure(&item.stats.usage)),
    ];
    let titles = view.items.iter().map(|item| item.item.title.clone());
    let table = figures_table(
        &[
            "ITEM",
            "SESSIONS",
            "SUBMISSIONS",
            "CHANGE\nREQUESTS",
            "TO DONE",
            "TOKENS",
            "COST",
            "TITLE",
        ],
        &columns,
        TextColumn::Last(titles.collect()),
        width,
    );
    format!("{table}\n{}", footnote(&view.workforce.usage, width))
}

/// The column of a table of figures that gives way when the terminal is too narrow.
enum TextColumn {
    /// The names of agents, which keep their end: the owner before it is often the same.
    First(Vec<String>),
    /// The titles of items, which keep their start.
    Last(Vec<String>),
}

/// The least columns a text gets before the columns move closer together.
const TEXT_ROOM: usize = 20;

/// A table of `figures`, whose cells are never broken, with `text` cut to the rest of `width`.
/// The first column is aligned left, the figures right.
fn figures_table(
    header: &[&str],
    figures: &[Vec<String>],
    text: TextColumn,
    width: Option<usize>,
) -> Table {
    let (text_index, figures_header) = match text {
        TextColumn::First(_) => (0, &header[1..]),
        TextColumn::Last(_) => (header.len() - 1, &header[..header.len() - 1]),
    };
    let taken: usize = figures_header
        .iter()
        .zip(figures)
        .map(|(title, cells)| {
            let title = title.lines().map(crate::text::display_width).max();
            widest(cells).max(title.unwrap_or(0))
        })
        .sum();
    let room =
        |padding: usize| width.map(|width| width.saturating_sub(taken + padding * header.len()));
    let (right_padding, room) = match room(2) {
        Some(wide) if wide < TEXT_ROOM => (0, room(1)),
        wide => (1, wide),
    };
    let room = room.map(|room| room.max(crate::text::display_width(header[text_index])));
    let mut columns = figures.to_vec();
    match text {
        TextColumn::First(names) => columns.insert(
            0,
            names
                .iter()
                .map(|name| {
                    let name = room.map_or(name.clone(), |room| cut_start(name, room));
                    paint(theme::agent(), name)
                })
                .collect(),
        ),
        TextColumn::Last(titles) => columns.push(
            titles
                .iter()
                .map(|title| room.map_or(title.clone(), |room| crate::text::cut(title, room)))
                .collect(),
        ),
    }

    let mut table = table(header);
    table.set_content_arrangement(ContentArrangement::Disabled);
    for row in 0..columns[0].len() {
        table.add_row(columns.iter().map(|cells| cells[row].clone()));
    }
    for (index, column) in table.column_iter_mut().enumerate() {
        column.set_padding((1, right_padding));
        if index != 0 && index != text_index {
            column.set_cell_alignment(CellAlignment::Right);
        }
    }
    table
}

/// `text` cut to `room` columns, starting with `…` when anything was cut.
fn cut_start(text: &str, room: usize) -> String {
    let whole = crate::text::display_width(text);
    if whole <= room {
        return text.to_owned();
    }
    let kept = text
        .char_indices()
        .map(|(index, _)| &text[index..])
        .find(|end| crate::text::display_width(end) < room)
        .unwrap_or("");
    format!("…{kept}")
}

/// A figure of the summary or of a table. A `*` after it says that something is left out, which
/// the [`footnote`] names.
struct Figure {
    style: Style,
    text: String,
    leaves_out: bool,
}

impl Figure {
    fn new(style: Style, text: String) -> Self {
        Self {
            style,
            text,
            leaves_out: false,
        }
    }

    fn plain(count: usize) -> Self {
        Self::new(Style::new(), crate::text::count(count as u64))
    }

    /// Nothing is known, or there is nothing to know.
    fn unknown() -> Self {
        Self::new(theme::text_dimmed(), "-".to_string())
    }

    fn leaving_out(self, leaves_out: bool) -> Self {
        Self { leaves_out, ..self }
    }

    fn styled(self, style: Style) -> Self {
        Self { style, ..self }
    }
}

impl std::fmt::Display for Figure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", paint(self.style, &self.text))?;
        if self.leaves_out {
            write!(formatter, "{}", paint(theme::attention(), "*"))?;
        }
        Ok(())
    }
}

/// `figures` below each other, their last digits aligned: where any has a `*`, the others end in
/// a space.
fn column(figures: Vec<Figure>) -> Vec<String> {
    let any_leaves_out = figures.iter().any(|figure| figure.leaves_out);
    let cells = figures.into_iter().map(|figure| {
        let room = if any_leaves_out && !figure.leaves_out {
            " "
        } else {
            ""
        };
        format!("{figure}{room}")
    });
    aligned_right(cells.collect())
}

fn aligned_right(cells: Vec<String>) -> Vec<String> {
    let width = widest(&cells);
    cells
        .into_iter()
        .map(|cell| {
            let padding = width - crate::text::display_width(&cell);
            format!("{}{cell}", " ".repeat(padding))
        })
        .collect()
}

fn widest(cells: &[String]) -> usize {
    cells
        .iter()
        .map(|cell| crate::text::display_width(cell))
        .max()
        .unwrap_or(0)
}

/// How many sessions, with a `*` when the figures beside it leave some of them out.
fn sessions_figure(sessions: usize, usage: &UsageStats) -> Figure {
    Figure::plain(sessions).leaving_out(usage.uncounted > 0)
}

/// How many failed, in the error color when any did.
fn failed_figure(failed: u64) -> Figure {
    let style = match failed {
        0 => theme::text_dimmed(),
        _ => theme::error(),
    };
    Figure::new(style, crate::text::count(failed))
}

fn tokens_figure(usage: &UsageStats) -> Figure {
    let tokens = usage.tokens.sum();
    let leaves_out = usage.turns_without_tokens > 0;
    if usage.counted == 0 || (tokens == 0 && leaves_out) {
        return Figure::unknown().leaving_out(leaves_out);
    }
    Figure::new(Style::new(), crate::text::tokens(tokens)).leaving_out(leaves_out)
}

fn cost_figure(usage: &UsageStats) -> Figure {
    let leaves_out = usage.turns_without_cost > 0;
    if usage.cost.is_empty() {
        return Figure::unknown().leaving_out(leaves_out);
    }
    let costs: Vec<String> = usage
        .cost
        .iter()
        .map(|(currency, micros)| cost(*micros, currency))
        .collect();
    Figure::new(theme::text_bold(), costs.join(" · ")).leaving_out(leaves_out)
}

fn turn_time_figure(usage: &UsageStats) -> Figure {
    match usage.counted {
        0 => Figure::unknown(),
        _ => Figure::new(Style::new(), crate::text::duration(usage.turn_time_ms)),
    }
}

fn model_time_figure(usage: &UsageStats) -> Figure {
    split_time_figure(usage, usage.time.model_time_ms())
}

fn tool_time_figure(usage: &UsageStats) -> Figure {
    split_time_figure(usage, usage.time.tool_time_ms)
}

fn split_time_figure(usage: &UsageStats, millis: u64) -> Figure {
    let figure = match usage.time.counted {
        0 => Figure::unknown(),
        _ => Figure::new(Style::new(), crate::text::duration(millis)),
    };
    figure.leaving_out(only_time_uncounted(usage) > 0)
}

fn tool_calls_figure(usage: &UsageStats) -> Figure {
    match usage.counted {
        0 => Figure::unknown(),
        _ => Figure::new(Style::new(), crate::text::count(usage.tool_calls)),
    }
}

fn failed_tool_calls_figure(usage: &UsageStats) -> Figure {
    match usage.counted {
        0 => Figure::unknown(),
        _ => failed_figure(usage.failed_tool_calls),
    }
}

/// The sessions whose use was counted, but not yet what of their time the model and the tools
/// took.
fn only_time_uncounted(usage: &UsageStats) -> usize {
    usage.time.uncounted.saturating_sub(usage.uncounted)
}

/// `* leaves out 21 turns without tokens, 10 turns without cost, 4 sessions not counted yet · costs
/// are the harness's estimates`: all that the figures with a `*` leave out, after a blank line.
/// Empty when they leave nothing out.
fn footnote(usage: &UsageStats, width: Option<usize>) -> String {
    let mut left_out = Vec::new();
    if usage.turns_without_tokens > 0 {
        let turns = count(usage.turns_without_tokens as usize, "turn", "turns");
        left_out.push(format!("{turns} without tokens"));
    }
    if usage.turns_without_cost > 0 {
        let turns = count(usage.turns_without_cost as usize, "turn", "turns");
        left_out.push(format!("{turns} without cost"));
    }
    if usage.uncounted > 0 {
        let sessions = count(usage.uncounted, "session", "sessions");
        left_out.push(format!("{sessions} not counted yet"));
    }
    let only_time = only_time_uncounted(usage);
    if only_time > 0 {
        let sessions = count(only_time, "session", "sessions");
        left_out.push(format!(
            "model and tools time of {sessions} not counted yet"
        ));
    }
    if left_out.is_empty() {
        return String::new();
    }
    let mut text = format!(" leaves out {}", left_out.join(", "));
    if !usage.cost.is_empty() {
        text.push_str(" · costs are the harness's estimates");
    }
    let line = format!(
        "{}{}",
        paint(theme::attention(), "*"),
        paint(theme::text_dimmed(), text)
    );
    format!("\n{}\n", fill(&line, width, "  "))
}

fn dimmed(text: &str) -> String {
    paint(theme::text_dimmed(), text)
}

fn bold(text: impl std::fmt::Display) -> String {
    paint(theme::text_bold(), text)
}

/// `43 done · 33m start to done · $3.39 an item · 1 done item of unknown cost`.
fn week_summary(stats: &ProjectStats) -> String {
    let done = crate::text::count(stats.done_lately as u64);
    let done = match stats.done_lately {
        0 => bold(done),
        _ => paint(theme::success(), done),
    };
    let mut parts = vec![format!("{done} {}", dimmed("done"))];
    if let Some(lead) = stats.median_lead_ms {
        let lead = bold(crate::text::duration(lead));
        parts.push(format!("{lead} {}", dimmed("start to done")));
    }
    for (currency, micros) in &stats.median_done_cost {
        let cost = bold(cost(*micros, currency));
        parts.push(format!("{cost} {}", dimmed("an item")));
    }
    if stats.done_cost_unknown > 0 {
        let items = count(stats.done_cost_unknown, "done item", "done items");
        parts.push(dimmed(&format!("{items} of unknown cost")));
    }
    parts.join(&dimmed(" · "))
}

/// `2 of 110 attempts failed · 21 of 98 done items sent back this week`. `None` when no attempt
/// ended and no item was done in it.
fn quality_summary(stats: &ProjectStats) -> Option<String> {
    let mut parts = Vec::new();
    if stats.attempts_lately > 0 {
        let failed = failed_figure(stats.failed_attempts_lately as u64);
        let attempts = crate::text::count(stats.attempts_lately as u64);
        parts.push(format!(
            "{failed} {}",
            dimmed(&format!("of {attempts} attempts failed"))
        ));
    }
    if stats.done_lately > 0 {
        let sent_back = crate::text::count(stats.sent_back_lately as u64);
        let done = count(stats.done_lately, "done item", "done items");
        parts.push(format!(
            "{} {}",
            bold(sent_back),
            dimmed(&format!("of {done} sent back"))
        ));
    }
    (!parts.is_empty()).then(|| format!("{} {}", parts.join(&dimmed(" · ")), dimmed("this week")))
}

/// `$1,068.28* · 2.2B* tokens · 22,431 tool calls, 504 failed`.
fn used_summary(usage: &UsageStats) -> String {
    if usage.counted == 0 {
        return dimmed("not counted yet");
    }
    let mut parts = Vec::new();
    if !usage.cost.is_empty() {
        parts.push(cost_figure(usage).to_string());
    } else if usage.turns_without_cost > 0 {
        let not_reported = Figure::new(theme::text_dimmed(), "cost not reported".to_string());
        parts.push(not_reported.leaving_out(true).to_string());
    }
    let tokens = tokens_figure(usage).styled(theme::text_bold());
    parts.push(format!("{tokens} {}", dimmed("tokens")));
    let calls = match usage.tool_calls {
        1 => "tool call",
        _ => "tool calls",
    };
    let tool_calls = tool_calls_figure(usage).styled(theme::text_bold());
    let mut tool_calls = format!("{tool_calls} {}", dimmed(calls));
    if usage.failed_tool_calls > 0 {
        let failed = failed_tool_calls_figure(usage);
        tool_calls.push_str(&format!("{} {failed} {}", dimmed(","), dimmed("failed")));
    }
    parts.push(tool_calls);
    parts.join(&dimmed(" · "))
}

/// `4d 13h  ██████████░░░░░░░░░░░░░░  █ model 1d 20h · ░ tools 2d 17h`. `None` when no session was
/// counted.
fn time_summary(usage: &UsageStats) -> Option<String> {
    if usage.counted == 0 {
        return None;
    }
    let total = turn_time_figure(usage).styled(theme::text_bold());
    let bar = match usage.time.counted {
        0 => String::new(),
        _ => format!("{}  ", time_bar(&usage.time, TIME_BAR_WIDTH)),
    };
    Some(format!(
        "{total}  {bar}{} {} {}{}{} {} {}",
        paint(theme::model_time(), MODEL_BLOCK),
        dimmed("model"),
        model_time_figure(usage),
        dimmed(" · "),
        paint(theme::tool_time(), TOOLS_BLOCK),
        dimmed("tools"),
        tool_time_figure(usage),
    ))
}

const MODEL_BLOCK: &str = "█";
const TOOLS_BLOCK: &str = "░";

/// `█████░░░░░░░`: how the time in turns splits into the model's and the tools', each with at
/// least one block if it took any. Blank without time.
fn time_bar(time: &TimeStats, width: usize) -> String {
    let (model, tools) = (time.model_time_ms(), time.tool_time_ms);
    if model == 0 && tools == 0 {
        return " ".repeat(width);
    }
    let share = model as f64 / (model as f64 + tools as f64);
    let blocks = ((share * width as f64).round() as usize)
        .clamp(usize::from(model > 0), width - usize::from(tools > 0));
    format!(
        "{}{}",
        paint(theme::model_time(), MODEL_BLOCK.repeat(blocks)),
        paint(theme::tool_time(), TOOLS_BLOCK.repeat(width - blocks))
    )
}

/// `███████▏  `: `value` against `most`, to an eighth of a column and never empty for a value
/// above zero, filled up to `width`.
fn share_bar(value: u64, most: u64, width: usize) -> String {
    const PARTIAL: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let eighths = match value {
        0 => 0,
        _ => {
            ((value as f64 / most as f64 * (width * 8) as f64).round() as usize).clamp(1, width * 8)
        }
    };
    let bar = format!("{}{}", "█".repeat(eighths / 8), PARTIAL[eighths % 8]);
    let padding = width - eighths.div_ceil(8);
    format!("{}{}", paint(theme::share(), bar), " ".repeat(padding))
}

/// What the agents are sorted by, the highest first, and what their bars compare.
enum AgentOrder<'a> {
    /// The cost in the only currency there is.
    Cost { currency: &'a str },
    /// Without a cost, or with costs in several currencies, which do not compare.
    TimeInTurns,
}

impl<'a> AgentOrder<'a> {
    fn of(workforce: &'a UsageStats) -> Self {
        let mut currencies = workforce.cost.keys();
        match (currencies.next(), currencies.next()) {
            (Some(currency), None) => Self::Cost { currency },
            (Some(_), Some(_)) | (None, _) => Self::TimeInTurns,
        }
    }

    fn measure(&self, usage: &UsageStats) -> u64 {
        match self {
            Self::Cost { currency } => usage.cost.get(*currency).copied().unwrap_or(0),
            Self::TimeInTurns => usage.turn_time_ms,
        }
    }

    /// Those that measure the same by their time in turns, then in the order they came.
    fn sorted<'view>(&self, agents: &'view [AgentStatsView]) -> Vec<&'view AgentStatsView> {
        let mut agents: Vec<&AgentStatsView> = agents.iter().collect();
        agents.sort_by_key(|agent| {
            let usage = &agent.stats.usage;
            std::cmp::Reverse((self.measure(usage), usage.turn_time_ms))
        });
        agents
    }
}

/// The bars of the agent lines, by how much room there is.
#[derive(Clone, Copy)]
enum AgentBars {
    ShareAndTime,
    Share,
    None,
}

/// `@ada/betty  $439.54* ██████████ 1d 18h █████░░░░░░░  251 sessions  6 failed` for each agent.
/// Too narrow a `width` takes the bar of the time first, then that of the share, then the start of
/// the names.
fn agent_lines(view: &StatsView, width: Option<usize>) -> Vec<String> {
    let order = AgentOrder::of(&view.workforce.usage);
    let agents = order.sorted(&view.agents);
    let most = agents
        .iter()
        .map(|agent| order.measure(&agent.stats.usage))
        .max()
        .unwrap_or(0);
    let figures = |figure: fn(&AgentStatsView) -> Figure| {
        column(agents.iter().map(|agent| figure(agent)).collect())
    };
    let costs = figures(|agent| cost_figure(&agent.stats.usage));
    let times = figures(|agent| turn_time_figure(&agent.stats.usage));
    let sessions = figures(|agent| Figure::plain(agent.stats.sessions));
    // The `*` of the count goes after its unit, so that no gap is left where there is none.
    let units: Vec<String> = agents
        .iter()
        .map(|agent| {
            let unit = match agent.stats.sessions {
                1 => "session",
                _ => "sessions",
            };
            Figure::new(theme::text_dimmed(), unit.to_string())
                .leaving_out(agent.stats.usage.uncounted > 0)
                .to_string()
        })
        .collect();
    let units_width = widest(&units);
    let failures = aligned_right(
        agents
            .iter()
            .map(|agent| match agent.stats.failed {
                0 => String::new(),
                failed => format!("{} {}", failed_figure(failed as u64), dimmed("failed")),
            })
            .collect(),
    );
    let names: Vec<String> = agents.iter().map(|agent| agent.agent.clone()).collect();

    let lines = |names: &[String], bars: AgentBars| -> Vec<String> {
        let names_width = widest(names);
        agents
            .iter()
            .enumerate()
            .map(|(row, agent)| {
                let usage = &agent.stats.usage;
                let share = || share_bar(order.measure(usage), most, SHARE_BAR_WIDTH);
                let (cost, time) = (&costs[row], &times[row]);
                let figures = match bars {
                    AgentBars::ShareAndTime => {
                        let split = time_bar(&usage.time, AGENT_TIME_BAR_WIDTH);
                        format!("{cost} {} {time} {split}", share())
                    }
                    AgentBars::Share => format!("{cost} {} {time}", share()),
                    AgentBars::None => format!("{cost}  {time}"),
                };
                let name = &names[row];
                let padding = names_width - crate::text::display_width(name);
                let unit = &units[row];
                let line = format!(
                    "  {}{}  {figures}  {} {}{}  {}",
                    paint(theme::agent(), name),
                    " ".repeat(padding),
                    sessions[row],
                    unit,
                    " ".repeat(units_width - crate::text::display_width(unit)),
                    failures[row]
                );
                line.trim_end().to_string()
            })
            .collect()
    };
    let Some(width) = width else {
        return lines(&names, AgentBars::ShareAndTime);
    };
    for bars in [AgentBars::ShareAndTime, AgentBars::Share] {
        let lines = lines(&names, bars);
        if widest(&lines) <= width {
            return lines;
        }
    }
    let whole = lines(&names, AgentBars::None);
    let too_wide = widest(&whole).saturating_sub(width);
    if too_wide == 0 {
        return whole;
    }
    let room = widest(&names).saturating_sub(too_wide).max(1);
    let names: Vec<String> = names.iter().map(|name| cut_start(name, room)).collect();
    lines(&names, AgentBars::None)
}

/// `this week: 5 done`, `3h05m start to done`, `$3.10 estimated a done item`, `1 done item of
/// unknown cost`, `2 of 9 attempts failed` and `1 of 5 done items sent back`, leaving out what
/// there is nothing to say about.
pub fn this_week(stats: &ProjectStats) -> Vec<String> {
    let mut parts = vec![format!(
        "this week: {} done",
        crate::text::count(stats.done_lately as u64)
    )];
    if let Some(lead) = stats.median_lead_ms {
        parts.push(format!("{} start to done", crate::text::duration(lead)));
    }
    for (currency, micros) in &stats.median_done_cost {
        parts.push(format!("{} estimated a done item", cost(*micros, currency)));
    }
    if stats.done_cost_unknown > 0 {
        parts.push(format!(
            "{} of unknown cost",
            count(stats.done_cost_unknown, "done item", "done items")
        ));
    }
    if stats.attempts_lately > 0 {
        parts.push(format!(
            "{} of {} attempts failed",
            crate::text::count(stats.failed_attempts_lately as u64),
            crate::text::count(stats.attempts_lately as u64)
        ));
    }
    if stats.done_lately > 0 {
        parts.push(format!(
            "{} of {} sent back",
            crate::text::count(stats.sent_back_lately as u64),
            count(stats.done_lately, "done item", "done items")
        ));
    }
    parts
}

/// The lines of [`item_stats`], [`turn_time`], [`check_runs`] and [`item_time`], those with
/// something to say.
pub fn item_stats_lines(stats: &ItemStats) -> Vec<String> {
    let mut lines = vec![item_stats(stats)];
    lines.extend(turn_time(&stats.usage));
    lines.extend(check_runs(&stats.checks));
    lines.push(item_time(&stats.time));
    lines
}

/// `time in turns 2h10m: model 25m · tools 1h45m (cargo test 1h02m, cargo build 18m, git 6m,
/// ...)`, and for how many counted sessions it is not known, as for those counted before tool
/// time was. The model's time is what no tool ran; the harness does not split its thinking from
/// its writing. `None` when nothing is known and nothing is missing but for sessions not counted at
/// all, which [`usage_stats`] names.
pub fn turn_time(usage: &UsageStats) -> Option<String> {
    let time = &usage.time;
    let mut parts = Vec::new();
    if time.counted > 0 {
        // Commands that ran at the same time each count it, and the tools once.
        let commands_ms = time
            .by_command
            .values()
            .fold(0u64, |sum, millis| sum.saturating_add(*millis));
        let overlap = if commands_ms > time.tool_time_ms {
            "; commands at the same time count in each"
        } else {
            ""
        };
        let tools = match top_commands(&time.by_command) {
            Some(commands) => format!(
                "tools {} ({commands}{overlap})",
                crate::text::duration(time.tool_time_ms)
            ),
            None => format!("tools {}", crate::text::duration(time.tool_time_ms)),
        };
        parts.push(format!(
            "time in turns {}: model {}",
            crate::text::duration(time.turn_time_ms),
            crate::text::duration(time.model_time_ms())
        ));
        parts.push(tools);
    }
    // Those not counted at all are named with what they used.
    let without_time = only_time_uncounted(usage);
    if without_time > 0 {
        parts.push(format!(
            "time not counted yet for {}",
            count(without_time, "session", "sessions")
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `checks 3 runs in 12m (2 at submission, 1 at the merge): test 9m, clippy 2m · 2 skipped,
/// passed on the same tree · 1m waiting for the check worktree`. `None` without a run.
pub fn check_runs(checks: &CheckStats) -> Option<String> {
    let runs = checks.at_submission + checks.at_merge;
    if runs == 0 {
        return None;
    }
    let mut first = format!(
        "checks {} in {} ({} at submission, {} at the merge)",
        count(runs, "run", "runs"),
        crate::text::duration(checks.ran_ms),
        checks.at_submission,
        checks.at_merge
    );
    let mut by_check: Vec<_> = checks.by_check.iter().collect();
    by_check.sort_by(|(a, a_ms), (b, b_ms)| b_ms.cmp(a_ms).then(a.cmp(b)));
    if !by_check.is_empty() {
        let each: Vec<String> = by_check
            .iter()
            .map(|(name, ms)| format!("{name} {}", crate::text::duration(**ms)))
            .collect();
        first.push_str(&format!(": {}", each.join(", ")));
    }
    let mut parts = vec![first];
    if checks.skipped > 0 {
        parts.push(format!(
            "{} skipped, passed on the same tree",
            checks.skipped
        ));
    }
    if checks.waited_ms > 0 {
        parts.push(format!(
            "{} waiting for the check worktree",
            crate::text::duration(checks.waited_ms)
        ));
    }
    Some(parts.join(" · "))
}

/// `item 2h before its first session · 3h in sessions · 1h waiting on a principal · 20m from
/// approval to merge`.
pub fn item_time(time: &ItemTime) -> String {
    let mut parts = vec![
        format!(
            "item {} before its first session",
            crate::text::duration(time.before_sessions_ms)
        ),
        format!("{} in sessions", crate::text::duration(time.in_sessions_ms)),
    ];
    if time.waiting_on_principal_ms > 0 {
        parts.push(format!(
            "{} waiting on a principal",
            crate::text::duration(time.waiting_on_principal_ms)
        ));
    }
    if let Some(approval) = time.approval_to_merge_ms {
        parts.push(format!(
            "{} from approval to merge",
            crate::text::duration(approval)
        ));
    }
    parts.join(" · ")
}

/// `3 sessions · 2 submissions · 4 change requests · 2d to done`, then what the sessions used as
/// [`usage_stats`] says it.
pub fn item_stats(stats: &ItemStats) -> String {
    let mut parts = vec![
        count(stats.sessions, "session", "sessions"),
        count(stats.submissions, "submission", "submissions"),
        count(stats.change_requests, "change request", "change requests"),
    ];
    if let Some(lead) = stats.lead_ms {
        parts.push(format!("{} to done", crate::text::duration(lead)));
    }
    parts.extend(usage_stats(&stats.usage));
    parts.join(" · ")
}

fn count(count: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        crate::text::count(count as u64),
        if count == 1 { one } else { many }
    )
}

/// `1.2M tokens`, `$4.12 estimated, 2 turns unreported`, `1h02m in turns`, `120 tool calls, 7
/// failed` and `1 session not counted yet`: what is known of what sessions used, and what is not.
/// Nothing for sessions that were neither counted nor started.
pub fn usage_stats(usage: &UsageStats) -> Vec<String> {
    let mut parts = Vec::new();
    if usage.counted > 0 {
        parts.push(match usage.tokens.sum() {
            0 if usage.turns_without_tokens > 0 => "tokens not reported".to_string(),
            tokens => format!(
                "{} tokens{}",
                crate::text::tokens(tokens),
                unreported(usage.turns_without_tokens)
            ),
        });
        // Without a cost and without a turn that left it out, nothing was used to cost.
        if usage.cost.is_empty() && usage.turns_without_cost > 0 {
            parts.push("cost not reported".to_string());
        }
        for (currency, micros) in &usage.cost {
            parts.push(format!(
                "{} estimated{}",
                cost(*micros, currency),
                unreported(usage.turns_without_cost)
            ));
        }
        parts.push(format!(
            "{} in turns",
            crate::text::duration(usage.turn_time_ms)
        ));
        let mut tool_calls = match usage.tool_calls {
            1 => "1 tool call".to_string(),
            calls => format!("{} tool calls", crate::text::count(calls)),
        };
        if usage.failed_tool_calls > 0 {
            tool_calls.push_str(&format!(
                ", {} failed",
                crate::text::count(usage.failed_tool_calls)
            ));
        }
        parts.push(tool_calls);
    }
    if usage.uncounted > 0 {
        parts.push(format!(
            "{} not counted yet",
            count(usage.uncounted, "session", "sessions")
        ));
    }
    parts
}

fn cost(micros: u64, currency: &str) -> String {
    crate::text::cost(micros as f64 / 1_000_000.0, currency)
}

/// `, 2 turns unreported`, or nothing when every turn was.
fn unreported(turns: u64) -> String {
    match turns {
        0 => String::new(),
        1 => ", 1 turn unreported".to_string(),
        turns => format!(", {turns} turns unreported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_say_what_the_sessions_used_and_what_is_not_known() {
        let mut usage = UsageStats {
            counted: 3,
            uncounted: 1,
            turns: 9,
            turns_without_cost: 2,
            turn_time_ms: 62 * 60_000,
            tool_calls: 120,
            failed_tool_calls: 7,
            ..UsageStats::default()
        };
        usage.tokens.output = 1_200_000;
        usage.cost.insert("USD".into(), 4_120_000);
        usage.cost.insert("EUR".into(), 500_000);
        let stats = ItemStats {
            sessions: 4,
            submissions: 2,
            change_requests: 2,
            lead_ms: Some(22 * 60_000),
            usage,
            ..ItemStats::default()
        };
        assert_eq!(
            item_stats(&stats),
            "4 sessions · 2 submissions · 2 change requests · 22m to done · 1.2M tokens \
             · 0.50 EUR estimated, 2 turns unreported · $4.12 estimated, 2 turns unreported \
             · 1h02m in turns · 120 tool calls, 7 failed · 1 session not counted yet"
        );
        let uncounted = ItemStats {
            sessions: 1,
            usage: UsageStats {
                uncounted: 1,
                ..UsageStats::default()
            },
            ..ItemStats::default()
        };
        assert_eq!(
            item_stats(&uncounted),
            "1 session · 0 submissions · 0 change requests · 1 session not counted yet"
        );
    }

    #[test]
    fn the_time_says_what_the_model_and_the_tools_took_and_what_is_not_known() {
        let minutes = |minutes: u64| minutes * 60_000;
        let usage = UsageStats {
            counted: 3,
            uncounted: 1,
            time: TimeStats {
                counted: 2,
                // The live session, and one counted before tool time was.
                uncounted: 2,
                turn_time_ms: minutes(130),
                tool_time_ms: minutes(105),
                by_kind: Default::default(),
                by_command: [
                    ("cargo test", 62),
                    ("cargo build", 18),
                    ("git", 6),
                    ("ls", 1),
                ]
                .into_iter()
                .map(|(command, time)| (command.to_string(), minutes(time)))
                .collect(),
            },
            ..UsageStats::default()
        };
        assert_eq!(
            turn_time(&usage).unwrap(),
            "time in turns 2h10m: model 25m · tools 1h45m (cargo test 1h02m, cargo build 18m, \
             git 6m, ...) · time not counted yet for 1 session"
        );
        let none = UsageStats {
            uncounted: 1,
            time: TimeStats {
                uncounted: 1,
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        assert_eq!(turn_time(&none), None, "the counts line names it");
        let parallel = UsageStats {
            counted: 1,
            time: TimeStats {
                counted: 1,
                turn_time_ms: minutes(20),
                tool_time_ms: minutes(10),
                by_command: [("cargo test", 10), ("cargo build", 8)]
                    .into_iter()
                    .map(|(command, time)| (command.to_string(), minutes(time)))
                    .collect(),
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        assert_eq!(
            turn_time(&parallel).unwrap(),
            "time in turns 20m: model 10m · tools 10m (cargo test 10m, cargo build 8m; commands \
             at the same time count in each)"
        );

        let checks = CheckStats {
            at_submission: 2,
            at_merge: 1,
            ran_ms: minutes(12),
            waited_ms: minutes(1),
            by_check: [("clippy", 2), ("test", 10)]
                .into_iter()
                .map(|(name, time)| {
                    (
                        wf_core::name::CommandName::new(name).unwrap(),
                        minutes(time),
                    )
                })
                .collect(),
            skipped: 2,
        };
        assert_eq!(
            check_runs(&checks).unwrap(),
            "checks 3 runs in 12m (2 at submission, 1 at the merge): test 10m, clippy 2m \
             · 2 skipped, passed on the same tree · 1m waiting for the check worktree"
        );
        assert_eq!(check_runs(&CheckStats::default()), None);

        let time = ItemTime {
            before_sessions_ms: minutes(120),
            in_sessions_ms: minutes(180),
            waiting_on_principal_ms: minutes(60),
            approval_to_merge_ms: Some(minutes(20)),
        };
        assert_eq!(
            item_time(&time),
            "item 2h00m before its first session · 3h00m in sessions · 1h00m waiting on a \
             principal · 20m from approval to merge"
        );
    }

    #[test]
    fn a_cost_is_not_reported_only_when_a_turn_left_it_out() {
        // Its agent failed before it answered the first prompt: nothing was used.
        let no_turn = UsageStats {
            counted: 1,
            ..UsageStats::default()
        };
        assert_eq!(
            usage_stats(&no_turn),
            ["0 tokens", "0.0s in turns", "0 tool calls"]
        );
        assert!(!cost_figure(&no_turn).leaves_out);
        let unreported = UsageStats {
            counted: 1,
            turns: 2,
            turns_without_cost: 2,
            ..UsageStats::default()
        };
        assert!(usage_stats(&unreported).contains(&"cost not reported".to_string()));
        assert!(cost_figure(&unreported).leaves_out);
    }

    const MINUTE: u64 = 60_000;
    const HOUR: u64 = 60 * MINUTE;

    /// What `counted` sessions used that left nothing out, with `cost` in millionths of a dollar.
    fn whole_usage(counted: usize, cost: u64, model_ms: u64, tools_ms: u64) -> UsageStats {
        let mut usage = UsageStats {
            counted,
            turns: counted as u64,
            turn_time_ms: model_ms + tools_ms,
            tool_calls: 1_200,
            failed_tool_calls: 4,
            time: TimeStats {
                counted,
                turn_time_ms: model_ms + tools_ms,
                tool_time_ms: tools_ms,
                by_command: [("cargo test".to_string(), tools_ms)].into(),
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        usage.tokens.output = 1_052_300_000;
        usage.cost.insert("USD".into(), cost);
        usage
    }

    fn agent(name: &str, failed: usize, usage: UsageStats) -> AgentStatsView {
        AgentStatsView {
            agent: format!("@ada/{name}"),
            stats: wf_core::stats::AgentStats {
                sessions: usage.counted + usage.uncounted,
                failed,
                usage,
                ..Default::default()
            },
        }
    }

    /// The stats of `agents`, whose sessions used `workforce` together, all on one item.
    fn view(workforce: UsageStats, agents: Vec<AgentStatsView>) -> StatsView {
        StatsView {
            items: vec![ItemStatsView {
                item: ItemRefView {
                    id: wf_core::id::TaskId::from_bytes([7; 32]),
                    title: "Admission checks the author and the shape of every event".into(),
                    state: wf_core::shown::ShownState::Done,
                    priority: None,
                },
                archived: true,
                stats: ItemStats {
                    sessions: workforce.counted + workforce.uncounted,
                    submissions: 8,
                    change_requests: 10,
                    lead_ms: Some(53 * HOUR),
                    usage: workforce.clone(),
                    ..ItemStats::default()
                },
            }],
            workforce: ProjectStats {
                done_lately: 43,
                sent_back_lately: 9,
                median_lead_ms: Some(33 * MINUTE),
                attempts: 500,
                failed_attempts: 13,
                attempts_lately: 60,
                failed_attempts_lately: 2,
                merged: 10,
                change_requests: 13,
                median_done_cost: [("USD".to_string(), 3_390_000)].into(),
                done_cost_unknown: 1,
                usage: workforce,
            },
            agents,
        }
    }

    /// Two agents of which nothing is left out, the cheaper one first by name.
    fn whole_view() -> StatsView {
        view(
            whole_usage(300, 1_068_280_000, 44 * HOUR, 65 * HOUR),
            vec![
                agent("betty", 0, whole_usage(1, 267_070_000, 4 * HOUR, 5 * HOUR)),
                agent(
                    "irene",
                    6,
                    whole_usage(299, 801_210_000, 40 * HOUR, 60 * HOUR),
                ),
            ],
        )
    }

    fn plain(text: String) -> String {
        anstream::adapter::strip_str(&text).to_string()
    }

    #[test]
    fn whole_figures_make_a_summary_without_a_footnote() {
        assert_eq!(
            plain(stats_for(&whole_view(), None)),
            "  this week   43 done · 33m start to done · $3.39 an item · 1 done item of unknown cost
  quality     2 of 60 attempts failed · 9 of 43 done items sent back this week
  used        $1,068.28 · 1.1B tokens · 1,200 tool calls, 4 failed
  time        4d 13h  ██████████░░░░░░░░░░░░░░  █ model 1d 20h · ░ tools 2d 17h
  commands    cargo test 2d 17h

  @ada/irene  $801.21 ██████████████████████████ 4d 4h █████░░░░░░░  299 sessions  6 failed
  @ada/betty  $267.07 ████████▋                  9h00m █████░░░░░░░    1 session

  wf stats agents · wf stats items for the full tables
"
        );
        assert!(!plain(agent_stats_for(&whole_view(), None)).contains('*'));
        assert!(!plain(item_stats_table_for(&whole_view(), None)).contains('*'));
    }

    #[test]
    fn what_a_figure_leaves_out_is_marked_and_named_in_one_footnote() {
        let mut irene = whole_usage(10, 5_000_000, HOUR, HOUR);
        irene.turns_without_tokens = 21;
        irene.turns_without_cost = 1;
        irene.uncounted = 4;
        // The four, and two that were counted before tool time was.
        irene.time.counted = 8;
        irene.time.uncounted = 6;
        let view = view(
            irene.clone(),
            vec![
                agent("irene", 0, irene),
                agent("betty", 0, whole_usage(2, 1_000_000, HOUR, HOUR)),
            ],
        );
        let footnote = "\n\n* leaves out 21 turns without tokens, 1 turn without cost, 4 sessions \
                        not counted yet, model and tools time of 2 sessions not counted yet · costs \
                        are the harness's estimates\n";
        let summary = plain(stats_for(&view, None));
        assert!(
            summary.contains("$5.00* · 1.1B* tokens · 1,200 tool calls"),
            "{summary}"
        );
        assert!(
            summary.contains("model 1h00m* · ░ tools 1h00m*"),
            "{summary}"
        );
        assert!(summary.contains("  14 sessions*"), "{summary}");
        assert!(summary.contains("   2 sessions\n"), "{summary}");
        assert!(summary.ends_with(footnote), "{summary}");

        let agents = plain(agent_stats_for(&view, None));
        let row = |name: &str| -> Vec<&str> {
            let row = agents.lines().find(|line| line.contains(name)).unwrap();
            row.split_whitespace().collect()
        };
        assert_eq!(
            row("irene"),
            [
                "@ada/irene",
                "14*",
                "0",
                "1.1B*",
                "$5.00*",
                "2h00m",
                "1h00m*",
                "1h00m*",
                "1,200",
                "4"
            ]
        );
        assert_eq!(
            row("betty"),
            [
                "@ada/betty",
                "2",
                "0",
                "1.1B",
                "$1.00",
                "2h00m",
                "1h00m",
                "1h00m",
                "1,200",
                "4"
            ]
        );
        // The digits stay below each other, with a `*` or without.
        let end_of = |name: &str, figure: &str| {
            let line = agents.lines().find(|line| line.contains(name)).unwrap();
            line.find(figure).unwrap() + figure.len()
        };
        assert_eq!(end_of("irene", "$5.00"), end_of("betty", "$1.00"));
        assert!(agents.ends_with(footnote), "{agents}");
        assert!(plain(item_stats_table_for(&view, None)).ends_with(footnote));
    }

    /// The names of the agents in the order of `text`.
    fn order(text: &str) -> Vec<&str> {
        text.split_whitespace()
            .filter_map(|word| word.strip_prefix("@ada/"))
            .collect()
    }

    #[test]
    fn costs_in_several_currencies_are_not_compared_so_time_orders_the_agents() {
        let mut euros = whole_usage(2, 0, 3 * HOUR, 3 * HOUR);
        euros.cost = [("EUR".to_string(), 1_000_000)].into();
        let dollars = whole_usage(2, 1_500_000_000, HOUR, 2 * HOUR);
        let mut both = whole_usage(4, 1_500_000_000, 4 * HOUR, 5 * HOUR);
        both.cost.extend(euros.cost.clone());
        let view = view(
            both,
            vec![agent("dollars", 0, dollars), agent("euros", 0, euros)],
        );
        let summary = plain(stats_for(&view, None));
        assert!(
            summary.contains("used        1.00 EUR · $1,500.00 · "),
            "{summary}"
        );
        assert_eq!(order(&summary), ["euros", "dollars"], "{summary}");
        assert!(
            summary.contains(&format!("1.00 EUR {} 6h00m", "█".repeat(26))),
            "{summary}"
        );
        assert!(
            summary.contains(&format!(
                "$1,500.00 {}{} 3h00m",
                "█".repeat(13),
                " ".repeat(13)
            )),
            "{summary}"
        );
        assert_eq!(
            order(&plain(agent_stats_for(&view, None))),
            ["euros", "dollars"]
        );
    }

    #[test]
    fn without_any_cost_time_orders_the_agents_and_the_cost_is_said_not_to_be_reported() {
        let without_cost = |hours: u64| {
            let mut usage = whole_usage(2, 0, hours * HOUR, hours * HOUR);
            usage.cost.clear();
            usage.turns_without_cost = 2;
            usage
        };
        let view = view(
            without_cost(5),
            vec![
                agent("short", 0, without_cost(1)),
                agent("long", 0, without_cost(4)),
            ],
        );
        let summary = plain(stats_for(&view, None));
        assert!(
            summary.contains("used        cost not reported* · 1.1B tokens"),
            "{summary}"
        );
        assert_eq!(order(&summary), ["long", "short"], "{summary}");
        assert!(
            summary.contains(&format!("@ada/long   -* {} 8h00m", "█".repeat(26))),
            "{summary}"
        );
        assert!(
            summary.ends_with("\n* leaves out 2 turns without cost\n"),
            "{summary}"
        );
    }

    #[test]
    fn sessions_that_are_all_uncounted_have_no_figures_but_are_named() {
        let uncounted = UsageStats {
            uncounted: 1,
            time: TimeStats {
                uncounted: 1,
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        let view = view(uncounted.clone(), vec![agent("irene", 0, uncounted)]);
        let summary = plain(stats_for(&view, None));
        assert!(
            summary.contains("  used        not counted yet\n\n"),
            "no line for the time or the commands: {summary}"
        );
        assert!(summary.contains("1 session*\n"), "{summary}");
        assert!(
            summary.ends_with("\n* leaves out 1 session not counted yet\n"),
            "{summary}"
        );
    }

    #[test]
    fn without_sessions_all_three_say_that_nothing_was_worked_on() {
        let nothing = StatsView {
            workforce: ProjectStats::default(),
            agents: Vec::new(),
            items: Vec::new(),
        };
        for text in [
            stats_for(&nothing, None),
            agent_stats_for(&nothing, None),
            item_stats_table_for(&nothing, None),
        ] {
            assert_eq!(text, "no items were worked on\n");
        }
    }

    #[test]
    fn a_narrow_terminal_takes_the_time_bar_then_the_cost_bar_then_the_names() {
        let view = whole_view();
        let irene = |width: usize| {
            let summary = plain(stats_for(&view, Some(width)));
            for line in summary.lines() {
                assert!(
                    crate::text::display_width(line) <= width,
                    "wider than {width}: {line}"
                );
            }
            let line = summary.lines().find(|line| line.ends_with("6 failed"));
            line.unwrap().to_string()
        };
        let whole = irene(200);
        assert!(whole.contains('░') && whole.contains("██"), "{whole}");
        let exactly = crate::text::display_width(&whole);
        assert_eq!(irene(exactly), whole);
        let without_time_bar = irene(exactly - 1);
        assert!(!without_time_bar.contains('░'), "{without_time_bar}");
        assert!(without_time_bar.contains("██"), "{without_time_bar}");
        assert_eq!(
            irene(60),
            "  @ada/irene  $801.21  4d 4h  299 sessions  6 failed"
        );
        assert_eq!(
            irene(48),
            "  …irene  $801.21  4d 4h  299 sessions  6 failed"
        );
    }

    #[test]
    fn a_title_is_cut_to_the_terminal_and_whole_when_piped() {
        let title = "Admission checks the author and the shape of every event";
        let piped = plain(item_stats_table_for(&whole_view(), None));
        assert!(piped.contains(title), "{piped}");
        let narrow = plain(item_stats_table_for(&whole_view(), Some(100)));
        assert_eq!(
            narrow.lines().count(),
            piped.lines().count(),
            "no title wraps: {narrow}"
        );
        assert!(narrow.contains("Admission checks") && narrow.contains('…'));
        for line in narrow.lines() {
            assert!(crate::text::display_width(line) <= 100, "{line}");
        }
    }

    #[test]
    fn a_narrow_agents_table_cuts_the_names_and_breaks_no_figure() {
        let piped = plain(agent_stats_for(&whole_view(), None));
        let narrow = plain(agent_stats_for(&whole_view(), Some(72)));
        assert_eq!(narrow.lines().count(), piped.lines().count(), "{narrow}");
        for line in narrow.lines() {
            assert!(crate::text::display_width(line) <= 72, "{line}");
        }
        for whole in ["…/irene", "$801.21", "4d 4h", "1d 16h", "2d 12h"] {
            assert!(narrow.contains(whole), "{whole}: {narrow}");
        }
    }

    #[test]
    fn a_bar_shows_every_share_above_zero() {
        let bar = |value| plain(share_bar(value, 1_000_000, 4));
        assert_eq!(bar(0), "    ");
        assert_eq!(bar(1), "▏   ");
        assert_eq!(bar(500_000), "██  ");
        assert_eq!(bar(1_000_000), "████");
        let split = |model, tools| {
            let time = TimeStats {
                turn_time_ms: model + tools,
                tool_time_ms: tools,
                ..TimeStats::default()
            };
            plain(time_bar(&time, 4))
        };
        assert_eq!(split(1, 1_000), "█░░░");
        assert_eq!(split(1_000, 1), "███░");
        assert_eq!(split(0, 1), "░░░░");
        assert_eq!(split(0, 0), "    ");
    }
}
