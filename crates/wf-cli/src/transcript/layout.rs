//! How a transcript is drawn in a terminal: each block laid out for a fixed width, so long lines
//! never wrap by themselves, as text with escape codes for its styles.

use anstyle::Style;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use wf_core::id::HashId;
use wf_core::session::{ChangedFile, FileChange};
use wf_harness::{Decider, Decision, Domain, Permission};
use wf_vcs::diff::{Content, DiffLine, FileDiff};

use super::{
    Asked, Block, CallContent, Compaction, CompactionStatus, FileEdit, Outcome, PlanEntry,
    PlanStatus, Prompter, Severity, StopReason, Subagent, SubagentEnd, Thinking, ToolCall,
};
use crate::markdown::WideTables;
use crate::rendered::RenderedText;
use crate::text::{cut, display_width};
use crate::theme;

/// Lines kept from the start and the end of long tool output: the tail holds the errors.
const HEAD: usize = 5;
const TAIL: usize = 5;
const DEFAULT_WIDTH: usize = 100;
const MAX_WIDTH: usize = 120;
const MIN_WIDTH: usize = 40;
/// Prompts up to this many lines are shown whole; longer ones are cut to their first line.
const PROMPT_LINES: usize = 10;
/// Where everything inside a turn starts.
const MARGIN: usize = 2;
/// Where what belongs to a tool call starts, under its name.
const NESTED: usize = 4;
/// The columns left of output and diffs under a tool call, after `NESTED`.
const GUTTER: usize = 2;

/// The width to lay out for: the terminal's, within readable bounds.
pub fn terminal_width() -> usize {
    terminal_size::terminal_size()
        .map_or(DEFAULT_WIDTH, |(width, _)| usize::from(width.0))
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

/// How a transcript, or the markdown of an item, is drawn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Color, box characters and rendered markdown.
    Styled(WideTables),
    /// The same layout as plain text: markdown as written, no color and no box characters.
    Raw,
}

/// How much of the transcript is shown.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    /// Briefs, commands and output cut short, and the harness's own lines left out.
    Abridged,
    Full,
}

/// What a block is, for the blank lines around it: tool calls follow each other closely, and a
/// turn's header sits right on top of its first block.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Spacing {
    Nothing,
    Header,
    Prose,
    Tool,
    Log,
    Other,
}

impl Spacing {
    /// What goes between a block that left off as `self` and one that starts as `next`.
    pub fn before(self, next: Spacing) -> &'static str {
        let tight = matches!(self, Spacing::Nothing | Spacing::Header)
            || (self == next && matches!(next, Spacing::Tool | Spacing::Log));
        if tight { "" } else { "\n" }
    }
}

impl Block {
    /// How the block starts.
    pub fn opens(&self) -> Spacing {
        match self {
            Block::Prose { .. } => Spacing::Prose,
            // Right under the calls whose changes they are.
            Block::Call { .. } | Block::Changes { .. } | Block::Subagent { .. } => Spacing::Tool,
            Block::Log(_) => Spacing::Log,
            Block::Continues { .. }
            | Block::Domain { .. }
            | Block::Prompt { .. }
            | Block::Answer { .. }
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Footer { .. }
            | Block::Compaction(_)
            | Block::Notice { .. } => Spacing::Other,
        }
    }

    /// How the block leaves off: the agent's header sits on top of what follows.
    pub fn leaves(&self) -> Spacing {
        match self {
            Block::Answer { .. } => Spacing::Header,
            Block::Continues { .. }
            | Block::Domain { .. }
            | Block::Prompt { .. }
            | Block::Prose { .. }
            | Block::Call { .. }
            | Block::Log(_)
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Footer { .. }
            | Block::Changes { .. }
            | Block::Subagent { .. }
            | Block::Compaction(_)
            | Block::Notice { .. } => self.opens(),
        }
    }

    /// Whether the block may show less abridged than in full.
    pub fn can_abridge(&self) -> bool {
        match self {
            Block::Prompt { .. }
            | Block::Call { .. }
            | Block::Log(_)
            | Block::Changes { .. }
            | Block::Subagent { .. }
            | Block::Compaction(_) => true,
            Block::Continues { .. }
            | Block::Domain { .. }
            | Block::Answer { .. }
            | Block::Prose { .. }
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Footer { .. }
            | Block::Notice { .. } => false,
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Layout {
    agent: String,
    width: usize,
    format: Format,
    verbosity: Verbosity,
    time_zone: TimeZone,
}

impl Layout {
    pub fn new(
        agent: &str,
        width: usize,
        format: Format,
        verbosity: Verbosity,
        time_zone: TimeZone,
    ) -> Self {
        Self {
            agent: agent.to_owned(),
            width,
            format,
            verbosity,
            time_zone,
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn verbosity(&self) -> Verbosity {
        self.verbosity
    }

    /// The same layout, showing as much as `verbosity` does.
    pub fn with_verbosity(&self, verbosity: Verbosity) -> Self {
        Self {
            verbosity,
            ..self.clone()
        }
    }

    /// The lines of `block`, each ending in a newline; empty when it shows nothing.
    pub fn block(&self, block: &Block) -> RenderedText {
        let text = match block {
            Block::Continues { session } => self.note(
                &format!("continues the conversation of session {}", session.short()),
                theme::text_dimmed(),
            ),
            Block::Domain { domain, decision } => self.domain(domain, decision.as_ref()),
            Block::Prompt { by, at, text } => self.prompt(*by, *at, text),
            Block::Answer { at } => self.turn_header(&self.agent, theme::agent().bold(), *at, ""),
            Block::Prose { kind, text, .. } => return self.prose(*kind, text),
            Block::Call { call, outcome } => self.finished_call(call, outcome),
            Block::Log(text) => self.log(text),
            Block::Plan(entries) => self.plan(entries),
            Block::Error { message, elapsed } => self.error(message, *elapsed),
            Block::Footer { reason, elapsed } => self.footer(reason, *elapsed),
            Block::Changes { files, .. } => self.changes(files),
            Block::Subagent {
                title, blocks, end, ..
            } => return self.subagent(title, blocks, end),
            Block::Compaction(compaction) => self.compaction(compaction),
            Block::Notice {
                severity,
                title,
                description,
            } => self.notice(severity, title, description.as_deref()),
        };
        text.into()
    }

    /// What shows of a call that is still open: running, or waiting for its permission request to
    /// be answered. It has no entry to open yet, so its whole command shows, abridged in the
    /// middle: agents often run what takes long, such as tests, on its last lines. With `now`,
    /// which only a reader that redraws can give, it says for how long it has been running.
    pub fn running(&self, call: &ToolCall, now: Option<Timestamp>) -> String {
        let right = match (&call.asked, now) {
            (Asked::Waiting, _) => "waiting for permission".to_owned(),
            (Asked::Not | Asked::Answered(_), Some(now)) => {
                format!("running {}", duration(now.duration_since(call.since)))
            }
            (Asked::Not | Asked::Answered(_), None) => "running".to_owned(),
        };
        let mut out = self.call_header(
            call,
            CallState::Open,
            ("…", theme::text_dimmed()),
            &right,
            theme::text_dimmed(),
        );
        out.push_str(&self.reason(call));
        out
    }

    /// What shows of a subagent still at work: its line, as an open call's, with how many calls
    /// it made so far.
    pub fn running_subagent(&self, subagent: &Subagent, now: Option<Timestamp>) -> String {
        let right = match now {
            Some(now) => format!("running {}", duration(now.duration_since(subagent.since))),
            None => "running".to_owned(),
        };
        let transcript = subagent.transcript();
        let made = count_calls(transcript.blocks()) + transcript.open_calls().len();
        self.subagent_line(
            ("…", theme::text_dimmed()),
            &subagent.title,
            made,
            &right,
            theme::text_dimmed(),
        )
    }

    /// What shows while the agent works on in the background, after its turn:
    /// `… 2 in the background: cargo test, Watch src`.
    pub fn running_background(&self, titles: &[String]) -> String {
        let glyph = "…";
        let room = self
            .width
            .saturating_sub(MARGIN + display_width(glyph) + 1)
            .max(10);
        let line = cut(&background_line(titles), room);
        format!(
            "{}{} {}\n",
            " ".repeat(MARGIN),
            self.styled(glyph, theme::text_dimmed()),
            self.styled(&line, theme::text_dimmed())
        )
    }

    /// `✓ Subagent  Read the tests  2 calls   4.1s`, and in full what it did, under it.
    fn subagent(&self, title: &str, blocks: &[Block], end: &SubagentEnd) -> RenderedText {
        let (glyph, right, style) = match end {
            SubagentEnd::Stopped { reason, elapsed } => {
                let (text, style) = stop_text(reason);
                let glyph = match reason {
                    StopReason::EndTurn => ("✓", theme::success()),
                    StopReason::Cancelled
                    | StopReason::MaxTokens
                    | StopReason::MaxTurnRequests
                    | StopReason::Refusal
                    | StopReason::Other(_) => ("✗", style),
                };
                let right = match reason {
                    StopReason::EndTurn => duration(*elapsed),
                    StopReason::Cancelled
                    | StopReason::MaxTokens
                    | StopReason::MaxTurnRequests
                    | StopReason::Refusal
                    | StopReason::Other(_) => format!("{text}  {}", duration(*elapsed)),
                };
                (glyph, right, style)
            }
            SubagentEnd::Failed { elapsed, .. } => (
                ("✗", theme::error()),
                format!("failed  {}", duration(*elapsed)),
                theme::error(),
            ),
            SubagentEnd::Unfinished => (
                ("·", theme::text_dimmed()),
                "unfinished".to_owned(),
                theme::text_dimmed(),
            ),
        };
        let mut out = self.subagent_line(glyph, title, count_calls(blocks), &right, style);
        if let SubagentEnd::Failed { message, .. } = end {
            for line in self.fit(message, NESTED, true) {
                out.push_str(&format!(
                    "{}{}\n",
                    " ".repeat(NESTED),
                    self.styled(&line, theme::error())
                ));
            }
        }
        let mut out = RenderedText::from(out);
        match self.verbosity {
            Verbosity::Abridged => {}
            Verbosity::Full => out.push(self.nested(blocks)),
        }
        out
    }

    /// The line of a subagent: its title, and how many calls it made.
    fn subagent_line(
        &self,
        (glyph, glyph_style): (&str, Style),
        title: &str,
        calls: usize,
        right: &str,
        right_style: Style,
    ) -> String {
        let name = "Subagent";
        let suffix = match calls {
            0 => String::new(),
            1 => "1 call".to_owned(),
            calls => format!("{calls} calls"),
        };
        let indent = MARGIN + display_width(glyph) + 1 + display_width(name) + 2;
        let reserved = [suffix.as_str(), right]
            .iter()
            .filter(|text| !text.is_empty())
            .map(|text| display_width(text) + 2)
            .sum::<usize>();
        let room = self.width.saturating_sub(indent + reserved).max(10);
        let title = cut(first_line(title), room);
        let mut left = format!(
            "{}{} {}  {title}",
            " ".repeat(MARGIN),
            self.styled(glyph, glyph_style),
            self.styled(name, theme::text_bold())
        );
        let mut left_width = indent + display_width(&title);
        if !suffix.is_empty() {
            left.push_str("  ");
            left.push_str(&self.styled(&suffix, theme::text_dimmed()));
            left_width += 2 + display_width(&suffix);
        }
        self.spread(&left, left_width, right, right_style)
    }

    /// The blocks of a subagent, laid out as the agent's own are, under its line. Its headers and
    /// its footer would only repeat the line.
    fn nested(&self, blocks: &[Block]) -> RenderedText {
        let shift = NESTED - MARGIN;
        let inner = Self {
            width: self.width.saturating_sub(shift),
            ..self.clone()
        };
        let indent = " ".repeat(shift);
        let mut out = RenderedText::default();
        let mut last = Spacing::Header;
        for block in blocks {
            if matches!(block, Block::Answer { .. } | Block::Footer { .. }) {
                continue;
            }
            let text = inner.block(block);
            if text.is_empty() {
                continue;
            }
            out.push_str(last.before(block.opens()));
            out.push(text.indented(shift, |line| {
                if line.is_empty() {
                    String::new()
                } else {
                    format!("{indent}{line}")
                }
            }));
            last = block.leaves();
        }
        out
    }

    fn styled(&self, text: &str, style: Style) -> String {
        match self.format {
            Format::Raw => text.to_owned(),
            Format::Styled(_) if text.is_empty() => String::new(),
            Format::Styled(_) => format!("{style}{text}{style:#}"),
        }
    }

    /// What goes left of a line under a tool call. A line there drew the eye away from the code
    /// it framed, so the indent alone sets output and diffs apart from the agent's text, and a
    /// bar only marks the output of a call that failed.
    fn gutter(&self, gutter: Gutter) -> String {
        match (gutter, self.format) {
            (Gutter::Blank, _) => "  ".to_owned(),
            (Gutter::Failed, Format::Styled(_)) => self.styled("│", theme::error()) + " ",
            (Gutter::Failed, Format::Raw) => "| ".to_owned(),
        }
    }

    /// One line of `left` with `right` flush against the right edge. `left_width` is how many
    /// columns `left` takes without its escape codes.
    fn spread(&self, left: &str, left_width: usize, right: &str, right_style: Style) -> String {
        if right.is_empty() {
            return format!("{left}\n");
        }
        let padding = self
            .width
            .saturating_sub(left_width + display_width(right))
            .max(2);
        format!(
            "{left}{}{}\n",
            " ".repeat(padding),
            self.styled(right, right_style)
        )
    }

    /// Cuts or wraps each line of `text` to the width left after `indent` columns.
    fn fit(&self, text: &str, indent: usize, wrap: bool) -> Vec<String> {
        let room = self.width.saturating_sub(indent).max(10);
        text.lines()
            .flat_map(|line| {
                let line = line.trim_end();
                if display_width(line) <= room {
                    vec![line.to_owned()]
                } else if wrap {
                    let options = textwrap::Options::new(room).break_words(true);
                    textwrap::wrap(line, options)
                        .into_iter()
                        .map(|part| part.into_owned())
                        .collect()
                } else {
                    vec![cut(line, room)]
                }
            })
            .collect()
    }

    /// The first and last lines when there are many, unless `--full`.
    fn abridged(&self, lines: Vec<String>) -> Vec<Line> {
        if self.verbosity == Verbosity::Full || lines.len() <= HEAD + TAIL + 1 {
            return lines.into_iter().map(Line::Text).collect();
        }
        let hidden = lines.len() - HEAD - TAIL;
        let mut kept: Vec<Line> = Vec::with_capacity(HEAD + TAIL + 1);
        let mut lines = lines.into_iter();
        kept.extend(lines.by_ref().take(HEAD).map(Line::Text));
        kept.push(Line::Hidden(hidden));
        kept.extend(lines.skip(hidden).map(Line::Text));
        kept
    }

    /// Lines in a gutter under a tool call.
    fn guttered(&self, lines: Vec<Line>, gutter: Gutter, style: impl Fn(&str) -> Style) -> String {
        let left = format!("{}{}", " ".repeat(NESTED), self.gutter(gutter));
        let mut out = String::new();
        for line in lines {
            match line {
                Line::Text(text) if text.is_empty() => out.push_str(left.trim_end()),
                Line::Text(text) => {
                    out.push_str(&left);
                    out.push_str(&self.styled(&text, style(&text)));
                }
                Line::Hidden(count) => {
                    out.push_str(&left);
                    out.push_str(&self.hidden(count));
                }
            }
            out.push('\n');
        }
        out
    }

    fn hidden(&self, count: usize) -> String {
        self.styled(&format!("… {count} lines hidden"), theme::text_dimmed())
    }

    fn time(&self, at: Timestamp) -> String {
        at.to_zoned_datetime(self.time_zone.clone())
            .strftime("%H:%M")
            .to_string()
    }

    /// `brief  00:49`, with what goes at the right edge.
    fn turn_header(&self, speaker: &str, style: Style, at: Timestamp, right: &str) -> String {
        let time = self.time(at);
        let left = format!(
            "{}  {}",
            self.styled(speaker, style),
            self.styled(&time, theme::text_dimmed())
        );
        self.spread(
            &left,
            display_width(speaker) + 2 + display_width(&time),
            right,
            theme::text_dimmed(),
        )
    }

    /// A paragraph of the agent's text, rendered as markdown unless raw.
    pub fn prose(&self, kind: Thinking, text: &str) -> RenderedText {
        if text.trim().is_empty() {
            return RenderedText::default();
        }
        let margin = " ".repeat(MARGIN);
        let room = self.width - MARGIN;
        let mut rendered = match self.format {
            Format::Raw => self.fit(text.trim_end(), MARGIN, true).join("\n").into(),
            Format::Styled(wide_tables) => {
                crate::markdown::render(text, Some(room), "", wide_tables)
            }
        };
        rendered.trim_end();
        let thought = match (kind, self.format) {
            (Thinking::Thought, Format::Styled(_)) => Some(theme::text_dimmed().italic()),
            (Thinking::Message, _) | (Thinking::Thought, Format::Raw) => None,
        };
        rendered.indented(MARGIN, |line| {
            if anstream::adapter::strip_str(line)
                .to_string()
                .trim()
                .is_empty()
            {
                return String::new();
            }
            match thought {
                Some(style) => {
                    let line = line.replace("\x1b[0m", &format!("\x1b[0m{style}"));
                    format!("{margin}{style}{line}{style:#}")
                }
                None => format!("{margin}{line}"),
            }
        })
    }

    /// The harness's own lines, only with `--full`.
    fn log(&self, text: &str) -> String {
        match self.verbosity {
            Verbosity::Abridged => String::new(),
            Verbosity::Full => {
                let mut out = String::new();
                for line in self.fit(text, MARGIN + 4, true) {
                    let label = self.styled("log", theme::text_dimmed());
                    out.push_str(&format!(
                        "{}{label} {}\n",
                        " ".repeat(MARGIN),
                        self.styled(&line, theme::text_dimmed())
                    ));
                }
                out
            }
        }
    }

    /// Who decided whether the sandbox lets the agent connect to `domain`, and why.
    fn domain(&self, domain: &Domain, decision: Option<&Decision>) -> String {
        let Some(decision) = decision else {
            let text = format!("connection to {domain} refused: nobody decided on it yet");
            return self.note(&text, theme::text_dimmed());
        };
        let (verdict, style) = match decision.permission {
            Permission::Allow => ("allowed", theme::text_dimmed()),
            Permission::Deny => ("denied", theme::error()),
        };
        let by = decided_by(&decision.by);
        let reason = match &decision.reason {
            Some(reason) => format!(": {reason}"),
            None => String::new(),
        };
        let text = format!("connections to {domain} {verdict} by {by}{reason}");
        self.note(&text, style)
    }

    /// Something wf says in the transcript.
    fn note(&self, text: &str, style: Style) -> String {
        let mut out = String::new();
        for line in self.fit(text, MARGIN, true) {
            out.push_str(&format!(
                "{}{}\n",
                " ".repeat(MARGIN),
                self.styled(&line, style)
            ));
        }
        out
    }

    /// A prompt keeps its lines, cut to its first line when it is long, unless `--full`.
    fn prompt(&self, by: Prompter, at: Timestamp, text: &str) -> String {
        let speaker = match by {
            Prompter::Brief => "brief",
            Prompter::Wf | Prompter::WfDuringTurn => "wf",
            Prompter::Agent => &self.agent,
        };
        let style = theme::daemon().bold();
        let lines = text.trim_end().lines().count();
        let mut out = String::new();
        match self.verbosity {
            Verbosity::Abridged if lines > PROMPT_LINES => {
                let count = format!("{lines} lines");
                out.push_str(&self.turn_header(speaker, style, at, &count));
                let summary = text
                    .lines()
                    .map(|line| line.trim().trim_start_matches('#').trim())
                    .find(|line| !line.is_empty())
                    .unwrap_or("");
                out.push_str(&format!(
                    "{}{}\n",
                    " ".repeat(MARGIN),
                    cut(summary, self.width - MARGIN)
                ));
            }
            Verbosity::Abridged | Verbosity::Full => {
                out.push_str(&self.turn_header(speaker, style, at, ""));
                // Line by line as written: a prompt is wf's text, and markdown would join lines.
                let margin = " ".repeat(MARGIN);
                let room = self.width.saturating_sub(MARGIN).max(10);
                for line in text.trim_end().lines() {
                    let line = line.trim_end();
                    if line.is_empty() {
                        out.push('\n');
                        continue;
                    }
                    let hanging = " ".repeat(hanging_indent(line));
                    let options = textwrap::Options::new(room)
                        .subsequent_indent(&hanging)
                        .break_words(true);
                    for part in textwrap::wrap(line, options) {
                        out.push_str(&format!("{margin}{part}\n"));
                    }
                }
            }
        }
        out
    }

    fn error(&self, message: &str, elapsed: Option<SignedDuration>) -> String {
        let text = cut(first_line(message), self.width - MARGIN - 2);
        let left = format!(
            "{}{} {}",
            " ".repeat(MARGIN),
            self.styled("✗", theme::error()),
            self.styled(&text, theme::error())
        );
        let elapsed = elapsed.map(duration).unwrap_or_default();
        self.spread(
            &left,
            MARGIN + 2 + display_width(&text),
            &elapsed,
            theme::text_dimmed(),
        )
    }

    /// `✓ context compacted`, and under it the summary, abridged as the output of a call is. While
    /// it runs, the line alone: what came of the summary so far may still be replaced.
    fn compaction(&self, compaction: &Compaction) -> String {
        let dimmed = theme::text_dimmed();
        let (glyph, glyph_style, text, style) = match &compaction.status {
            CompactionStatus::Running => ("…", dimmed, "compacting the context", dimmed),
            CompactionStatus::Completed => {
                ("✓", theme::success(), "context compacted", Style::new())
            }
            CompactionStatus::Failed => (
                "✗",
                theme::error(),
                "compacting the context failed",
                theme::error(),
            ),
            CompactionStatus::Cancelled => {
                ("·", dimmed, "compacting the context was cancelled", dimmed)
            }
            CompactionStatus::Unfinished => {
                ("·", dimmed, "compacting the context: unfinished", dimmed)
            }
            CompactionStatus::Other(status) => (
                "·",
                dimmed,
                &*format!("compacting the context: {}", first_line(status)),
                dimmed,
            ),
        };
        let mut out = format!(
            "{}{} {}\n",
            " ".repeat(MARGIN),
            self.styled(glyph, glyph_style),
            self.styled(&cut(text, self.width - MARGIN - 2), style)
        );
        if compaction.status == CompactionStatus::Running {
            return out;
        }
        if let Some(error) = &compaction.error {
            out.push_str(&self.under(error, theme::error()));
        }
        out.push_str(&self.quoted(&compaction.summary, false));
        out
    }

    /// `✗ error  You've hit your limit`, whole, and its description under it. The severity is
    /// written out, so it does not take a color to tell.
    fn notice(&self, severity: &Severity, title: &str, description: Option<&str>) -> String {
        let (glyph, name, style) = match severity {
            Severity::Info => ("·", "info", theme::text_dimmed()),
            Severity::Warning => ("!", "warning", theme::warning()),
            Severity::Error => ("✗", "error", theme::error()),
            Severity::Other(other) => ("·", first_line(other), theme::text_bold()),
        };
        let label = cut(&format!("{glyph} {name}"), self.width / 2);
        let indent = MARGIN + display_width(&label) + 2;
        let mut lines = self.fit(title, indent, true).into_iter();
        let mut out = format!(
            "{}{}  {}\n",
            " ".repeat(MARGIN),
            self.styled(&label, style),
            lines.next().unwrap_or_default()
        );
        for line in lines {
            out.push_str(&format!("{}{line}\n", " ".repeat(indent)));
        }
        out.push_str(&self.under(description.unwrap_or_default(), theme::text_dimmed()));
        out
    }

    /// `text`, wrapped, under the line it belongs to.
    fn under(&self, text: &str, style: Style) -> String {
        self.fit(text, NESTED, true)
            .iter()
            .map(|line| format!("{}{}\n", " ".repeat(NESTED), self.styled(line, style)))
            .collect()
    }

    /// `finished` and how long the turn took.
    fn footer(&self, reason: &StopReason, elapsed: Option<SignedDuration>) -> String {
        let (text, style) = stop_text(reason);
        let elapsed = elapsed.map(duration).unwrap_or_default();
        self.spread(
            &self.styled(text, style),
            display_width(text),
            &elapsed,
            theme::text_dimmed(),
        )
    }

    /// `3 files changed`, then a line for each, folded to its header as in the diff; the first
    /// and last of many unless `--full`.
    fn changes(&self, files: &[ChangedFile]) -> String {
        let mut out = self.changes_title(files);
        let lines = files.iter().map(|file| self.changed_file(file)).collect();
        for line in self.abridged(lines) {
            match line {
                Line::Text(text) => out.push_str(&text),
                Line::Hidden(count) => {
                    let text = format!("… {count} files hidden");
                    out.push_str(&format!(
                        "{}{}\n",
                        " ".repeat(NESTED),
                        self.styled(&text, theme::text_dimmed())
                    ));
                }
            }
        }
        out
    }

    /// The files a snapshot changed, opened to their diff: each header with its lines under it,
    /// once the device of the session sent them; until then, or when it could not, the headers
    /// and why there are no lines.
    pub fn opened_changes(
        &self,
        files: &[ChangedFile],
        diff: Option<&Result<Vec<FileDiff>, String>>,
    ) -> String {
        let mut out = self.changes_title(files);
        let (note, style) = match diff {
            Some(Ok(diffs)) => {
                for diff in diffs {
                    out.push_str(&self.changed_file(&diff.changed()));
                    out.push_str(&self.file_lines(diff));
                }
                return out;
            }
            Some(Err(error)) => (format!("no diff: {error}"), theme::error()),
            None => ("asking for the diff…".to_owned(), theme::text_dimmed()),
        };
        for file in files {
            out.push_str(&self.changed_file(file));
        }
        for line in self.fit(&note, NESTED, true) {
            out.push_str(&format!(
                "{}{}\n",
                " ".repeat(NESTED),
                self.styled(&line, style)
            ));
        }
        out
    }

    /// The lines of the hunks of `diff`, as under an edit.
    fn file_lines(&self, diff: &FileDiff) -> String {
        let Content::Text(hunks) = &diff.content else {
            return self.guttered(vec![Line::Text("binary".to_owned())], Gutter::Blank, |_| {
                theme::text_dimmed()
            });
        };
        let body: Vec<String> = hunks
            .iter()
            .enumerate()
            .flat_map(|(index, hunk)| {
                let gap = (index > 0).then(|| "⋯".to_owned());
                gap.into_iter().chain(
                    hunk.lines
                        .iter()
                        .map(|line| format!("{}{}", line.marker(), line.text())),
                )
            })
            .collect();
        let lines = self.fit(&body.join("\n"), NESTED + GUTTER, false);
        self.guttered(
            lines.into_iter().map(Line::Text).collect(),
            Gutter::Blank,
            |line| {
                if line.starts_with('+') {
                    theme::diff_added()
                } else if line.starts_with('-') {
                    theme::diff_removed()
                } else {
                    theme::text_dimmed()
                }
            },
        )
    }

    fn changes_title(&self, files: &[ChangedFile]) -> String {
        let title = match files.len() {
            1 => "1 file changed".to_owned(),
            count => format!("{count} files changed"),
        };
        format!(
            "{}{}\n",
            " ".repeat(MARGIN),
            self.styled(&title, theme::text_dimmed())
        )
    }

    /// `src/lib.rs (new)  +12 −3` under the title, with its newline.
    fn changed_file(&self, file: &ChangedFile) -> String {
        let what = match &file.change {
            FileChange::Added => " (new)".to_owned(),
            FileChange::Deleted => " (deleted)".to_owned(),
            FileChange::Modified => String::new(),
            FileChange::Renamed { from } => format!(" (from {from})"),
        };
        let (added, removed) = (format!("+{}", file.added), format!("−{}", file.removed));
        let counts_width = display_width(&added) + 1 + display_width(&removed);
        let room = self.width.saturating_sub(NESTED + counts_width + 2);
        let path = cut(
            &file.path,
            room.saturating_sub(display_width(&what)).max(10),
        );
        let left = format!(
            "{}{}{}",
            " ".repeat(NESTED),
            self.styled(&path, theme::text_bold()),
            self.styled(&what, theme::text_dimmed())
        );
        let left_width = NESTED + display_width(&path) + display_width(&what);
        let padding = self.width.saturating_sub(left_width + counts_width).max(2);
        format!(
            "{left}{}{} {}\n",
            " ".repeat(padding),
            self.styled(&added, theme::diff_added()),
            self.styled(&removed, theme::diff_removed())
        )
    }

    fn plan(&self, entries: &[PlanEntry]) -> String {
        let mut out = format!(
            "{}{}\n",
            " ".repeat(MARGIN),
            self.styled("plan", theme::text_bold())
        );
        for entry in entries {
            let marker = match entry.status {
                PlanStatus::Completed => "✓",
                PlanStatus::InProgress => "◐",
                PlanStatus::Pending => "○",
            };
            let line = cut(first_line(&entry.content), self.width - NESTED - 2);
            out.push_str(&format!("{}{marker} {line}\n", " ".repeat(NESTED)));
        }
        out
    }

    /// `✓ Bash  cargo test  allowed by you     3.2s`, wrapped instead of cut with `--full`.
    fn call_header(
        &self,
        call: &ToolCall,
        state: CallState,
        (glyph, glyph_style): (&str, Style),
        right: &str,
        right_style: Style,
    ) -> String {
        let name = if call.name.is_empty() {
            "Tool"
        } else {
            &call.name
        };
        let summary = summary(call, name);
        let mut suffix = Vec::new();
        if let Some(changes) = diff_counts(&call.content) {
            suffix.push(changes);
        }
        // A verdict with a reason goes on a line of its own, under the call.
        let verdict = self
            .verdict(&call.asked)
            .filter(|_| !has_reason(&call.asked));
        if let Some((verdict, _)) = &verdict {
            suffix.push(verdict.clone());
        }
        let suffix = suffix.join("  ");
        let indent = MARGIN + display_width(glyph) + 1 + display_width(name) + 2;
        let reserved = [&suffix, right]
            .iter()
            .filter(|text| !text.is_empty())
            .map(|text| display_width(text) + 2)
            .sum::<usize>();
        let room = self.width.saturating_sub(indent + reserved).max(10);
        let mut lines = match (state, self.verbosity) {
            (CallState::Finished, Verbosity::Abridged) => {
                let first = match summary.lines().nth(1) {
                    Some(_) => format!("{} …", first_line(&summary)),
                    None => summary.clone(),
                };
                vec![cut(&first, room)]
            }
            (CallState::Open, _) | (CallState::Finished, Verbosity::Full) => {
                self.wrap_under(&summary, indent, reserved)
            }
        }
        .into_iter();
        let first = lines.next().unwrap_or_default();
        let mut left = format!(
            "{}{} {}  {first}",
            " ".repeat(MARGIN),
            self.styled(glyph, glyph_style),
            self.styled(name, theme::text_bold())
        );
        let mut left_width = indent + display_width(&first);
        if !suffix.is_empty() {
            let suffix_style = match &verdict {
                Some((_, Permission::Deny)) => theme::error(),
                Some((_, Permission::Allow)) | None => theme::text_dimmed(),
            };
            left.push_str("  ");
            left.push_str(&self.styled(&suffix, suffix_style));
            left_width += 2 + display_width(&suffix);
        }
        let mut out = self.spread(&left, left_width, right, right_style);
        for line in self.abridged(lines.collect()) {
            out.push_str(&" ".repeat(indent));
            match line {
                Line::Text(text) => out.push_str(&text),
                Line::Hidden(count) => out.push_str(&self.hidden(count)),
            }
            out.push('\n');
        }
        out
    }

    /// `text` wrapped to the width after `indent` columns, its first line shorter by `reserved`.
    fn wrap_under(&self, text: &str, indent: usize, reserved: usize) -> Vec<String> {
        let room = self.width.saturating_sub(indent).max(10);
        let placeholder = " ".repeat(reserved.min(room / 2));
        let mut lines = Vec::new();
        for line in text.lines() {
            let initial = if lines.is_empty() {
                placeholder.as_str()
            } else {
                ""
            };
            let options = textwrap::Options::new(room)
                .initial_indent(initial)
                .break_words(true);
            for part in textwrap::wrap(line, options) {
                lines.push(part.into_owned());
            }
        }
        if let Some(first) = lines.first_mut() {
            *first = first[placeholder.len().min(first.len())..].to_owned();
        }
        lines
    }

    /// `allowed by you`, or nothing for an allow nobody weighed, unless `--full`.
    fn verdict(&self, asked: &Asked) -> Option<(String, Permission)> {
        let Asked::Answered(decision) = asked else {
            return None;
        };
        let unweighed = decision.by == Decider::FixedPermissions
            && decision.permission == Permission::Allow
            && decision.reason.is_none();
        if unweighed && self.verbosity == Verbosity::Abridged {
            return None;
        }
        let by = decided_by(&decision.by);
        let verb = match decision.permission {
            Permission::Allow => "allowed",
            Permission::Deny => "denied",
        };
        Some((format!("{verb} by {by}"), decision.permission))
    }

    /// `denied by hook sh: no edits today`: who decided the permission request of `call`, and
    /// why, when the decider said why.
    fn reason(&self, call: &ToolCall) -> String {
        let Asked::Answered(Decision {
            reason: Some(reason),
            ..
        }) = &call.asked
        else {
            return String::new();
        };
        let Some((verdict, permission)) = self.verdict(&call.asked) else {
            return String::new();
        };
        let style = match permission {
            Permission::Allow => theme::text_dimmed(),
            Permission::Deny => theme::error(),
        };
        self.under(&format!("{verdict}: {reason}"), style)
    }

    fn finished_call(&self, call: &ToolCall, outcome: &Outcome) -> String {
        let (glyph, state, style) = match outcome {
            Outcome::Completed(at) => (
                ("✓", theme::success()),
                duration(at.duration_since(call.since)),
                theme::text_dimmed(),
            ),
            Outcome::Failed(at) => (
                ("✗", theme::error()),
                format!("failed  {}", duration(at.duration_since(call.since))),
                theme::error(),
            ),
            Outcome::Denied => (("✗", theme::error()), String::new(), theme::text_dimmed()),
            Outcome::Allowed => (("✓", theme::success()), String::new(), theme::text_dimmed()),
            Outcome::Unfinished => (
                ("·", theme::text_dimmed()),
                "unfinished".to_owned(),
                theme::text_dimmed(),
            ),
        };
        let mut out = self.call_header(call, CallState::Finished, glyph, &state, style);
        out.push_str(&self.reason(call));
        let failed = matches!(outcome, Outcome::Failed(_));
        let edits = edits(&call.content).count();
        for part in &call.content {
            match part {
                CallContent::Edit(edit) => out.push_str(&self.diff(edit, edits > 1)),
                CallContent::Text(text) => out.push_str(&self.output(text, failed)),
                // Only an open call still has one; a finished call has its output instead.
                CallContent::Terminal(_) => {}
            }
        }
        out
    }

    fn output(&self, text: &str, failed: bool) -> String {
        self.quoted(unfenced(text), failed)
    }

    /// Long text under the line it belongs to: its first and last lines, each cut to the width,
    /// or in full, wrapped.
    fn quoted(&self, text: &str, failed: bool) -> String {
        let text = anstream::adapter::strip_str(text).to_string();
        let lines = self.fit(
            text.trim_end(),
            NESTED + GUTTER,
            self.verbosity == Verbosity::Full,
        );
        let (gutter, style) = if failed {
            (Gutter::Failed, Style::new())
        } else {
            (Gutter::Blank, theme::text_dimmed())
        };
        self.guttered(self.abridged(lines), gutter, |_| style)
    }

    /// The changed lines of one file, each hunk after a `⋯`, under the file's label when the
    /// call changed several. A move, a copy or a binary file has its label alone.
    fn diff(&self, edit: &FileEdit, titled: bool) -> String {
        let body: Vec<String> = edit
            .hunks()
            .iter()
            .flat_map(|hunk| {
                std::iter::once("⋯".to_owned()).chain(
                    hunk.lines
                        .iter()
                        .map(|line| format!("{}{}", line.marker(), line.text())),
                )
            })
            .collect();
        let lines = self.fit(&body.join("\n"), NESTED + GUTTER, false);
        let mut out = String::new();
        if titled {
            out.push_str(&format!(
                "{}{}\n",
                " ".repeat(NESTED),
                self.styled(&edit.label(), theme::text_bold())
            ));
        }
        out.push_str(&self.guttered(self.abridged(lines), Gutter::Blank, |line| {
            if line.starts_with('+') {
                theme::diff_added()
            } else if line.starts_with('-') {
                theme::diff_removed()
            } else {
                theme::text_dimmed()
            }
        }));
        out
    }
}

/// `Bash  cargo test`: what a call does, in a line, for a list of sessions.
pub fn call_line(call: &ToolCall) -> String {
    let name = if call.name.is_empty() {
        "Tool"
    } else {
        &call.name
    };
    format!("{name}  {}", first_line(&summary(call, name)))
}

/// `2 in the background: cargo test, Watch src`: what the agent runs in the background, by
/// title, for a list of sessions.
pub fn background_line(titles: &[String]) -> String {
    let count = titles.len();
    let titles = titles
        .iter()
        .map(|title| first_line(title))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{count} in the background: {titles}")
}

/// Whether a call is still open, which decides how much of its command its header shows.
#[derive(Clone, Copy)]
enum CallState {
    Open,
    Finished,
}

#[derive(Clone, Copy)]
enum Gutter {
    Blank,
    Failed,
}

enum Line {
    Text(String),
    Hidden(usize),
}

/// `finished`, `stopped: out of tokens`: what a turn ended for, in a word or two.
fn stop_text(reason: &StopReason) -> (&str, Style) {
    let warn = theme::warning();
    match reason {
        StopReason::EndTurn => ("finished", theme::text_dimmed()),
        StopReason::Cancelled => ("stopped", warn),
        StopReason::MaxTokens => ("stopped: out of tokens", warn),
        StopReason::MaxTurnRequests => ("stopped: too many requests", warn),
        StopReason::Refusal => ("refused", warn),
        StopReason::Other(other) => (other.as_str(), warn),
    }
}

/// `decider` as the principal reads it.
fn decided_by(decider: &Decider) -> String {
    match decider {
        Decider::Principal => "you".to_owned(),
        Decider::FixedPermissions
        | Decider::Rules
        | Decider::Hook { .. }
        | Decider::Model { .. }
        | Decider::Agent { .. } => decider.to_string(),
    }
}

/// How many calls the blocks hold, those of the subagents among them as well.
fn count_calls(blocks: &[Block]) -> usize {
    blocks
        .iter()
        .map(|block| match block {
            Block::Call { .. } => 1,
            Block::Subagent { blocks, .. } => count_calls(blocks),
            Block::Continues { .. }
            | Block::Domain { .. }
            | Block::Prompt { .. }
            | Block::Answer { .. }
            | Block::Prose { .. }
            | Block::Log(_)
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Footer { .. }
            | Block::Changes { .. }
            | Block::Compaction(_)
            | Block::Notice { .. } => 0,
        })
        .sum()
}

fn has_reason(asked: &Asked) -> bool {
    matches!(
        asked,
        Asked::Answered(Decision {
            reason: Some(_),
            ..
        })
    )
}

/// Where the wrapped lines of `line` start: under its text, past its indent and list marker.
fn hanging_indent(line: &str) -> usize {
    let text = line.trim_start();
    let indent = line.len() - text.len();
    let marker = ["- ", "* "]
        .iter()
        .find(|marker| text.starts_with(**marker))
        .map_or(0, |marker| marker.len());
    indent + marker
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("")
}

/// What a call does, in a line: the changed files for an edit, otherwise its title without the
/// tool's name in front.
fn summary(call: &ToolCall, name: &str) -> String {
    let labels: Vec<String> = edits(&call.content).map(FileEdit::label).collect();
    if !labels.is_empty() {
        return labels.join(", ");
    }
    let title = call.title.trim();
    let title = title
        .strip_prefix(name)
        .filter(|rest| rest.starts_with(' '))
        .map_or(title, str::trim_start);
    title.trim_matches('`').to_owned()
}

/// What ACP says a call of `kind` does, for agents that do not name their tools.
pub(super) fn kind_name(kind: &str) -> &'static str {
    match kind {
        "read" => "Read",
        "edit" => "Edit",
        "delete" => "Delete",
        "move" => "Move",
        "search" => "Search",
        "execute" => "Run",
        "think" => "Think",
        "fetch" => "Fetch",
        "switch_mode" => "Mode",
        _ => "Tool",
    }
}

/// The files a call changed.
fn edits(content: &[CallContent]) -> impl Iterator<Item = &FileEdit> {
    content.iter().filter_map(|part| match part {
        CallContent::Edit(edit) => Some(edit),
        CallContent::Text(_) | CallContent::Terminal(_) => None,
    })
}

/// `+3 -1` over all the diffs of a call; nothing when none has lines, as for a move alone.
fn diff_counts(content: &[CallContent]) -> Option<String> {
    let lines: Vec<&DiffLine> = edits(content)
        .flat_map(FileEdit::hunks)
        .flat_map(|hunk| &hunk.lines)
        .collect();
    if lines.is_empty() {
        return None;
    }
    let added = lines
        .iter()
        .filter(|line| matches!(line, DiffLine::Added { .. }))
        .count();
    let removed = lines
        .iter()
        .filter(|line| matches!(line, DiffLine::Removed { .. }))
        .count();
    Some(format!("+{added} -{removed}"))
}

/// Tool output without the markdown fence some agents wrap it in.
fn unfenced(text: &str) -> &str {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return text;
    };
    let Some((info, body)) = rest.split_once('\n') else {
        return text;
    };
    if info.contains('`') {
        return text;
    }
    body.strip_suffix("```").unwrap_or(body)
}

fn duration(elapsed: SignedDuration) -> String {
    crate::text::duration(u64::try_from(elapsed.as_millis()).unwrap_or_default())
}

pub(super) fn paragraph_boundary(text: &str) -> Option<usize> {
    let mut fence: Option<(char, usize)> = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if !line.ends_with('\n') {
            break;
        }
        let trimmed = line.trim_start();
        let marker = trimmed.chars().next().unwrap_or(' ');
        let count = trimmed
            .chars()
            .take_while(|character| *character == marker)
            .count();
        if matches!(marker, '`' | '~') && count >= 3 {
            match fence {
                None => fence = Some((marker, count)),
                Some((opening, length))
                    if marker == opening
                        && count >= length
                        && trimmed[count..].trim().is_empty() =>
                {
                    fence = None
                }
                Some(_) => {}
            }
        }
        offset += line.len();
        if fence.is_none() && line.trim().is_empty() {
            return Some(offset);
        }
    }
    None
}
