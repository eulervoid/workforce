//! Markdown for a terminal: bold, italic, headings, lists with hanging indents, quotes, inline
//! code, fenced code and tables, as text with escape codes for its styles.

use anstyle::Style;
use comfy_table::{
    Cell, CellAlignment, ColumnConstraint, ContentArrangement, ContentLineStyle, LineStyle, Table,
    TableStyle, Width,
};
use pulldown_cmark::{Alignment, Event, LinkType, Options, Parser, Tag, TagEnd};

use crate::rendered::RenderedText;
use crate::text::display_width;
use crate::theme;
use crate::view::WrittenMentionView;
use wf_core::refs::mentions_in_prose;

/// What becomes of a table wider than the width its text is rendered for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WideTables {
    /// The text in its cells wraps between words until it fits; it stays wider than the width
    /// when its longest words do not fit.
    Wrapped,
    /// Each row stays on one line, for a view that scrolls sideways.
    Unwrapped,
}

/// `text` rendered with every line indented by `indent` and wrapped to `width` columns, indent
/// included, or not at all. Words longer than the width, such as URLs, are left whole.
pub fn render(
    text: &str,
    width: Option<usize>,
    indent: &str,
    wide_tables: WideTables,
) -> RenderedText {
    write(text, width, indent, wide_tables, None, &[])
}

/// [`render`] of `text`, with each of its `mentions` in the color of whom it names.
pub fn render_with_mentions(
    text: &str,
    width: Option<usize>,
    indent: &str,
    wide_tables: WideTables,
    mentions: &[WrittenMentionView],
) -> RenderedText {
    write(text, width, indent, wide_tables, None, mentions)
}

/// [`render`] of `text` as the list item it was written as, with `marker` for its bullet: the
/// lines after the first, and the paragraphs and lists nested in it, continue under the text
/// rather than under the marker: `(1)[ ] text` for a step.
pub fn render_after(
    marker: &str,
    text: &str,
    width: Option<usize>,
    indent: &str,
    wide_tables: WideTables,
) -> RenderedText {
    write(
        &format!("- {text}"),
        width,
        indent,
        wide_tables,
        Some(marker.to_owned()),
        &[],
    )
}

fn write(
    text: &str,
    width: Option<usize>,
    indent: &str,
    wide_tables: WideTables,
    first_marker: Option<String>,
    mentions: &[WrittenMentionView],
) -> RenderedText {
    let mut writer = MarkdownWriter {
        width,
        base: indent.to_owned(),
        wide_tables,
        out: RenderedText::default(),
        mentions,
        prose: String::new(),
        line: String::new(),
        lists: Vec::new(),
        quotes: 0,
        first_marker,
        marker: None,
        styles: Vec::new(),
        links: Vec::new(),
        in_code: false,
        table: TableCells::default(),
    };
    for event in Parser::new_ext(text, Options::ENABLE_TABLES) {
        writer.event(event);
    }
    writer.out
}

/// The cells of the table being written, as their styled text.
#[derive(Default)]
struct TableCells {
    alignments: Vec<Alignment>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// A rule under the header, and a line between the columns.
const TABLE_STYLE: TableStyle = TableStyle::new()
    .header_lines(ContentLineStyle::none().junction('│'))
    .header_separator(LineStyle::none().fill('─').junction('┼'))
    .content_lines(ContentLineStyle::none().junction('│'));

impl TableCells {
    /// The lines of the table, its columns as wide as their widest cell; with `room`, the cells
    /// wrap between words to fit it, as far as the longest words allow.
    fn lay_out(self, room: Option<usize>) -> Vec<String> {
        let mut table = Table::new();
        table.load_style(TABLE_STYLE);
        match room {
            Some(room) => table
                .set_content_arrangement(ContentArrangement::Dynamic)
                .set_width(columns(room)),
            None => table.set_content_arrangement(ContentArrangement::Disabled),
        };
        let longest_words: Vec<usize> = (0..self.alignments.len())
            .map(|index| {
                std::iter::once(&self.header)
                    .chain(&self.rows)
                    .filter_map(|row| row.get(index))
                    .flat_map(|cell| cell.split(' '))
                    .map(display_width)
                    .max()
                    .unwrap_or(0)
            })
            .collect();
        table.set_header(self.header.into_iter().map(Cell::new_owned));
        for row in self.rows {
            table.add_row(row.into_iter().map(Cell::new_owned));
        }
        // The table starts and ends with its text, not with a space.
        let last = self.alignments.len().saturating_sub(1);
        for (index, (alignment, longest_word)) in
            self.alignments.iter().zip(longest_words).enumerate()
        {
            let Some(column) = table.column_mut(index) else {
                continue;
            };
            column.set_padding((u16::from(index > 0), u16::from(index < last)));
            column.set_cell_alignment(match alignment {
                Alignment::None | Alignment::Left => CellAlignment::Left,
                Alignment::Center => CellAlignment::Center,
                Alignment::Right => CellAlignment::Right,
            });
            let narrowest = columns(longest_word).saturating_add(column.padding_width());
            column.set_constraint(ColumnConstraint::LowerBoundary(Width::Fixed(narrowest)));
        }
        table
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }
}

/// A width as `comfy-table` counts it.
fn columns(width: usize) -> u16 {
    u16::try_from(width).unwrap_or(u16::MAX)
}

struct MarkdownWriter<'a> {
    width: Option<usize>,
    /// What every line starts with.
    base: String,
    wide_tables: WideTables,
    out: RenderedText,
    /// The mentions to color, wherever the text has them outside code.
    mentions: &'a [WrittenMentionView],
    /// Text since the last markup, not in `line` yet: the parser may split a mention, as at `_`.
    prose: String,
    /// The inline text of the block being written.
    line: String,
    lists: Vec<List>,
    quotes: usize,
    /// The marker of the first list item in place of its bullet, until that item starts.
    first_marker: Option<String>,
    /// The marker of the item being written, until its first line is out.
    marker: Option<String>,
    styles: Vec<Style>,
    /// Where each open link goes, shown after its text when that is not the address itself.
    links: Vec<Option<String>>,
    in_code: bool,
    table: TableCells,
}

#[derive(Default)]
struct List {
    /// The next number, or `None` for bullets.
    next: Option<u64>,
    /// The width of the marker of the item being written, which what follows its first line
    /// lines up after.
    hang: usize,
}

impl MarkdownWriter<'_> {
    /// What a line of the innermost list item starts with, before its marker.
    fn indent(&self) -> String {
        let outer = self.lists.split_last().map_or(&[][..], |(_, outer)| outer);
        format!(
            "{}{}{}",
            self.base,
            "│ ".repeat(self.quotes),
            " ".repeat(outer.iter().map(|list| list.hang).sum())
        )
    }

    /// What the first line of a block starts with, the marker of its item if that is not out yet,
    /// and what its other lines start with, as wide.
    fn line_starts(&mut self) -> (String, String) {
        let indent = self.indent();
        let first = match self.marker.take() {
            Some(marker) => format!("{indent}{marker}"),
            None => match self.lists.last() {
                Some(list) => format!("{indent}{}", " ".repeat(list.hang)),
                None => indent.clone(),
            },
        };
        let rest = format!(
            "{indent}{}",
            " ".repeat(display_width(&first) - display_width(&indent))
        );
        (first, rest)
    }

    /// Moves the text since the last markup to the line, its mentions colored.
    fn write_prose(&mut self) {
        let prose = std::mem::take(&mut self.prose);
        if self.mentions.is_empty() {
            self.line.push_str(&prose);
            return;
        }
        let mut written = 0;
        for (range, mention) in mentions_in_prose(&prose) {
            let mention = mention.to_string();
            let Some(known) = self.mentions.iter().find(|known| known.written == mention) else {
                continue;
            };
            let style = theme::actor(known.kind);
            self.line.push_str(&prose[written..range.start]);
            self.line.push_str(&format!("{style}{mention}{style:#}"));
            self.restyle();
            written = range.end;
        }
        self.line.push_str(&prose[written..]);
    }

    fn flush(&mut self) {
        if self.line.is_empty() {
            return;
        }
        let line = std::mem::take(&mut self.line);
        let (first, rest) = self.line_starts();
        match self.width {
            Some(width) => {
                let options = textwrap::Options::new(width)
                    .break_words(false)
                    .word_separator(textwrap::WordSeparator::AsciiSpace)
                    .word_splitter(textwrap::WordSplitter::NoHyphenation)
                    .initial_indent(&first)
                    .subsequent_indent(&rest);
                self.out.push_str(&textwrap::fill(&line, options));
            }
            None => {
                for (index, part) in line.split('\n').enumerate() {
                    if index > 0 {
                        self.out.push_str("\n");
                    }
                    self.out.push_str(if index == 0 { &first } else { &rest });
                    self.out.push_str(part);
                }
            }
        }
        self.out.push_str("\n");
    }

    fn blank(&mut self) {
        if self.lists.is_empty() {
            self.out.push_str("\n");
        }
    }

    fn style_on(&mut self, style: Style) {
        self.line.push_str(&style.to_string());
        self.styles.push(style);
    }

    fn style_off(&mut self) {
        self.styles.pop();
        self.line.push_str(&anstyle::Reset.to_string());
        self.restyle();
    }

    /// Starts again the styles still open, after a reset.
    fn restyle(&mut self) {
        for style in &self.styles {
            self.line.push_str(&style.to_string());
        }
    }

    /// Writes the table whose cells were read, in place of the text of its item or its quote.
    fn write_table(&mut self) {
        let table = std::mem::take(&mut self.table);
        let (first, rest) = self.line_starts();
        let indent = display_width(&first);
        let room = match self.wide_tables {
            WideTables::Wrapped => self.width.map(|width| width.saturating_sub(indent)),
            WideTables::Unwrapped => None,
        };
        let starts = std::iter::once(first).chain(std::iter::repeat(rest));
        let lines: Vec<(String, String)> = starts.zip(table.lay_out(room)).collect();
        self.out.push_table(&lines, indent);
        self.blank();
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "pulldown-cmark's `Event` and `LinkType` have variants this function does not draw"
    )]
    fn event(&mut self, event: Event<'_>) {
        if !matches!(event, Event::Text(_)) {
            self.write_prose();
        }
        match event {
            Event::Start(Tag::Strong) => self.style_on(theme::text_bold()),
            Event::Start(Tag::Emphasis) => self.style_on(Style::new().italic()),
            Event::Start(Tag::Heading { .. }) => self.style_on(theme::text_bold()),
            Event::End(TagEnd::Strong | TagEnd::Emphasis) => self.style_off(),
            Event::End(TagEnd::Heading(_)) => {
                self.style_off();
                self.flush();
                self.blank();
            }
            Event::Start(Tag::List(start)) => {
                self.flush();
                self.lists.push(List {
                    next: start,
                    hang: 0,
                });
            }
            Event::End(TagEnd::List(_)) => {
                self.lists.pop();
                self.blank();
            }
            Event::Start(Tag::Item) => {
                self.flush();
                let first_marker = self.first_marker.take();
                if let Some(list) = self.lists.last_mut() {
                    let marker = match (first_marker, &mut list.next) {
                        (Some(marker), _) => marker,
                        (None, Some(number)) => {
                            let marker = format!("{number}. ");
                            *number += 1;
                            marker
                        }
                        (None, None) => "• ".to_owned(),
                    };
                    list.hang = display_width(&marker);
                    self.marker = Some(marker);
                }
            }
            Event::End(TagEnd::Item) => self.flush(),
            Event::Start(Tag::BlockQuote(_)) => {
                self.flush();
                self.quotes += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                self.flush();
                self.quotes -= 1;
                self.blank();
            }
            Event::End(TagEnd::Paragraph) => {
                self.flush();
                self.blank();
            }
            Event::Start(Tag::Table(alignments)) => {
                self.flush();
                self.table.alignments = alignments;
            }
            // Each cell of the header is styled by itself, so that no style reaches past it.
            Event::Start(Tag::TableHead) => self.styles.push(theme::text_bold()),
            Event::End(TagEnd::TableHead) => {
                self.styles.pop();
            }
            Event::Start(Tag::TableRow) => self.table.rows.push(Vec::new()),
            Event::End(TagEnd::TableCell) => {
                let cell = std::mem::take(&mut self.line);
                match self.table.rows.last_mut() {
                    Some(row) => row.push(cell),
                    None => {
                        let bold = theme::text_bold();
                        self.table.header.push(format!("{bold}{cell}{bold:#}"));
                    }
                }
            }
            Event::End(TagEnd::Table) => self.write_table(),
            Event::Start(Tag::CodeBlock(_)) => {
                self.flush();
                self.in_code = true;
            }
            Event::End(TagEnd::CodeBlock) => {
                self.in_code = false;
                self.blank();
            }
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                ..
            }) => {
                let shown = match link_type {
                    LinkType::Autolink | LinkType::Email => None,
                    _ => Some(dest_url.into_string()),
                };
                self.links.push(shown);
            }
            Event::End(TagEnd::Link) => {
                if let Some(Some(destination)) = self.links.pop() {
                    let dimmed = theme::text_dimmed();
                    self.line
                        .push_str(&format!(" {dimmed}({destination}){dimmed:#}"));
                    self.restyle();
                }
            }
            Event::Text(text) if self.in_code => {
                let indent = self.indent();
                let dimmed = theme::text_dimmed();
                for line in text.lines() {
                    self.out
                        .push_str(&format!("{indent}    {dimmed}{line}{dimmed:#}\n"));
                }
            }
            Event::Text(text) => self.prose.push_str(&text),
            Event::Code(text) => {
                let code = theme::code();
                self.line.push_str(&format!("{code}{text}{code:#}"));
                self.restyle();
            }
            Event::SoftBreak => self.line.push(' '),
            Event::HardBreak => self.line.push('\n'),
            Event::Rule => {
                self.flush();
                let room = self
                    .width
                    .unwrap_or(40)
                    .saturating_sub(display_width(&self.indent()));
                let divider = theme::divider();
                self.out.push_str(&format!(
                    "{}{divider}{}{divider:#}\n",
                    self.indent(),
                    "─".repeat(room.min(40))
                ));
                self.blank();
            }
            Event::Html(text) | Event::InlineHtml(text) => self.line.push_str(&text),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &RenderedText) -> String {
        anstream::adapter::strip_str(text.as_str()).to_string()
    }

    fn render(text: &str, width: Option<usize>, indent: &str) -> RenderedText {
        super::render(text, width, indent, WideTables::Wrapped)
    }

    fn render_after(marker: &str, text: &str, width: Option<usize>, indent: &str) -> RenderedText {
        super::render_after(marker, text, width, indent, WideTables::Wrapped)
    }

    /// The text of each table in `rendered`, by the lines it says they have.
    fn tables(rendered: &RenderedText) -> Vec<String> {
        let plain = plain(rendered);
        let lines: Vec<&str> = plain.lines().collect();
        rendered
            .tables()
            .iter()
            .map(|table| lines[table.lines.clone()].join("\n"))
            .collect()
    }

    #[test]
    fn list_items_wrap_under_their_text() {
        assert_eq!(
            plain(&render(
                "- one two three four five six seven\n- next\n\nAfter.",
                Some(20),
                ""
            )),
            "• one two three four\n  five six seven\n• next\n\nAfter.\n\n"
        );
        assert_eq!(
            plain(&render("1. one two three", Some(14), "  ")),
            "  1. one two\n     three\n\n"
        );
    }

    #[test]
    fn wrapped_lines_keep_the_indent() {
        assert_eq!(
            plain(&render("one two three four five six", Some(16), "  ")),
            "  one two three\n  four five six\n\n"
        );
    }

    #[test]
    fn quotes_continue_under_their_bar() {
        assert_eq!(
            plain(&render("> one two three", Some(12), "  ")),
            "  │ one two\n  │ three\n\n\n"
        );
    }

    #[test]
    fn text_after_a_marker_continues_under_the_text() {
        let dimmed = theme::text_dimmed();
        let marker = format!("{dimmed}(1){dimmed:#}[ ] ");
        assert_eq!(
            plain(&render_after(&marker, "one two three", Some(20), "  ")),
            "  (1)[ ] one two\n         three\n\n"
        );
    }

    #[test]
    fn a_list_after_a_marker_lines_up_under_the_text() {
        // As written in a step: the nested list indented under `- [ ] `, four columns deep.
        let text = "one two three\n    - four five six\n    - seven\n\n  eight nine ten";
        assert_eq!(
            plain(&render_after("(1)[ ] ", text, Some(20), "  ")),
            "  (1)[ ] one two\n         three\n         • four five\n           six\n         • seven\n         eight nine\n         ten\n\n"
        );
        // The same as an ordinary nested list.
        assert_eq!(
            plain(&render("- one\n  - four five six", Some(14), "  ")),
            "  • one\n    • four\n      five six\n\n"
        );
    }

    #[test]
    fn long_words_and_code_are_not_broken() {
        assert_eq!(
            plain(&render(
                "see https://example.com/a-long/path",
                Some(12),
                "  "
            )),
            "  see\n  https://example.com/a-long/path\n\n"
        );
        assert_eq!(
            plain(&render(
                "```\nlet value = one + two + three;\n```",
                Some(12),
                "  "
            )),
            "      let value = one + two + three;\n\n"
        );
    }

    #[test]
    fn a_table_is_laid_out_in_columns_aligned_as_its_delimiter_row_says() {
        let source = "Before.\n\n| step | who | n | mid |\n|:-|---|--:|:-:|\n| one | ada **now** `x` | 7 | a |\n| 日本 | b | 12 | abcde |\n\nAfter.";
        let rendered = render(source, Some(60), "  ");
        let table = "  step │ who       │  n │  mid
  ─────┼───────────┼────┼──────
  one  │ ada now x │  7 │   a
  日本 │ b         │ 12 │ abcde";
        assert_eq!(
            plain(&rendered),
            format!("  Before.\n\n{table}\n\n  After.\n\n")
        );
        assert_eq!(tables(&rendered), [table]);
        assert_eq!(rendered.tables()[0].indent, 2);
        assert_eq!(rendered.tables()[0].width, 29);
        let bold = theme::text_bold();
        let code = theme::code();
        for styled in [
            format!("{bold}who{bold:#}"),
            format!("{bold}now{bold:#}"),
            format!("{code}x{code:#}"),
        ] {
            assert!(rendered.as_str().contains(&styled), "{rendered:?}");
        }
    }

    #[test]
    fn a_table_in_a_list_or_a_quote_goes_under_its_text() {
        let table = "| a | b |\n  |---|---|\n  | 1 | 2 |";
        assert_eq!(
            plain(&render(&format!("- one\n\n  {table}"), Some(20), "  ")),
            "  • one\n    a │ b\n    ──┼──\n    1 │ 2\n\n"
        );
        // The first thing in its item, it starts at the bullet or the number of the step.
        assert_eq!(
            plain(&render_after("(1)[ ] ", table, Some(20), "  ")),
            "  (1)[ ] a │ b\n         ──┼──\n         1 │ 2\n\n"
        );
        let quoted = render(
            "> | a | b |\n> |---|---|\n> | 1 | 2 |\n\nAfter.",
            Some(20),
            "",
        );
        assert_eq!(plain(&quoted), "│ a │ b\n│ ──┼──\n│ 1 │ 2\n\n\nAfter.\n\n");
        assert_eq!(quoted.tables()[0].lines, 0..3);
        assert_eq!(quoted.tables()[0].indent, 2);
    }

    const WIDE: &str = "| id | what |\n|---|---|\n| #k3f9ab | **one two** three four five |";

    #[test]
    fn the_cells_of_a_table_too_wide_wrap_between_words() {
        let rendered = render(WIDE, Some(24), "  ");
        assert_eq!(
            plain(&rendered),
            "  id      │ what
  ────────┼─────────────
  #k3f9ab │ one two
          │ three four
          │ five

"
        );
        for line in plain(&rendered).lines() {
            assert!(display_width(line) <= 24, "{line:?}");
        }
        // Its longest words do not fit: they stay whole, and the table is wider.
        assert_eq!(
            plain(&render(WIDE, Some(10), "  ")),
            "  id      │ what
  ────────┼──────
  #k3f9ab │ one
          │ two
          │ three
          │ four
          │ five

"
        );
    }

    #[test]
    fn a_table_for_a_view_that_scrolls_keeps_each_row_on_one_line() {
        let rendered = super::render(WIDE, Some(10), "  ", WideTables::Unwrapped);
        assert_eq!(
            plain(&rendered),
            "  id      │ what
  ────────┼────────────────────────
  #k3f9ab │ one two three four five

"
        );
        assert_eq!(rendered.tables()[0].width, 33);
    }

    #[test]
    fn nothing_wraps_without_a_width_and_blank_lines_stay_empty() {
        assert_eq!(
            plain(&render("one two three four five six\n\n- four", None, "  ")),
            "  one two three four five six\n\n  • four\n\n"
        );
    }

    #[test]
    fn links_keep_where_they_go() {
        assert_eq!(
            plain(&render(
                "read [the spec](docs/SPEC.md) or <https://example.com>",
                None,
                ""
            )),
            "read the spec (docs/SPEC.md) or https://example.com\n\n"
        );
    }
}
