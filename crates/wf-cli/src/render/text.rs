use std::io::IsTerminal;

use textwrap::core::Word;

use crate::markdown::{self, WideTables};
use crate::rendered::RenderedText;
use crate::theme;
use crate::transcript::Format;
use crate::view::ActorView;
use wf_core::id::HashId;

pub(crate) fn paint(style: anstyle::Style, text: impl std::fmt::Display) -> String {
    format!("{style}{text}{style:#}")
}

pub(super) fn paint_actor(actor: &ActorView) -> String {
    paint(theme::actor(actor.kind), &actor.label)
}

/// `2026-10-09 21:42` in the local time zone.
pub(super) fn short_time(timestamp: jiff::Timestamp) -> String {
    local_time(timestamp, "%Y-%m-%d %H:%M")
}

/// A timestamp of a view, in the time zone of this machine and the given format.
pub(super) fn local_time(timestamp: jiff::Timestamp, format: &str) -> String {
    timestamp
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime(format)
        .to_string()
}

pub(super) fn id_label(id: impl HashId) -> String {
    paint(theme::id(), format!("#{}", id.short()))
}

/// The width prose is wrapped to: the terminal's, but not so wide that lines are hard to read.
/// `None` when output is not a terminal, so lines read by a program are never broken.
pub(super) fn text_width() -> Option<usize> {
    terminal_width().map(|width| width.clamp(40, 100))
}

/// All columns of the terminal, for tables and bars. `None` when output is not a terminal.
pub(super) fn terminal_width() -> Option<usize> {
    terminal_size::terminal_size_of(std::io::stdout()).map(|(width, _)| usize::from(width.0))
}

/// `line` wrapped to `width` at spaces, continuing under `indent`; unchanged without a width.
/// Words longer than the width are left whole rather than broken, and so are figures of two words,
/// such as `4d 13h`.
pub(super) fn fill(line: &str, width: Option<usize>, indent: &str) -> String {
    match width {
        Some(width) => {
            let options = textwrap::Options::new(width)
                .break_words(false)
                .word_separator(textwrap::WordSeparator::Custom(words_and_figures))
                .word_splitter(textwrap::WordSplitter::NoHyphenation)
                .subsequent_indent(indent);
            textwrap::fill(line, options)
        }
        None => line.to_string(),
    }
}

/// The words of `line`, a figure of two words as one.
fn words_and_figures(line: &str) -> Box<dyn Iterator<Item = Word<'_>> + '_> {
    let mut words: Vec<Word> = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for word in textwrap::WordSeparator::AsciiSpace.find_words(line) {
        let is_continued = words
            .last()
            .is_some_and(|before| is_one_figure(before.word, word.word));
        if is_continued {
            words.pop();
        } else {
            start = end;
        }
        end += word.word.len() + word.whitespace.len();
        words.push(Word::from(&line[start..end]));
    }
    Box::new(words.into_iter())
}

/// Whether two words are one figure of [`crate::text::duration`], `4d 13h`, or of
/// [`crate::text::cost`], `0.42 EUR`. Codes for their style can be before and after both.
fn is_one_figure(first: &str, second: &str) -> bool {
    let ends_in_digit = |text: &str| text.ends_with(|end: char| end.is_ascii_digit());
    let unit = second.trim_start_matches(|digit: char| digit.is_ascii_digit());
    let days_and_hours = first.strip_suffix('d').is_some_and(ends_in_digit)
        && unit != second
        && unit.starts_with('h');
    let letters = second.chars().take_while(char::is_ascii_alphabetic);
    let is_currency = second.bytes().take(3).all(|byte| byte.is_ascii_uppercase());
    let cents = first.len().checked_sub(3).and_then(|dot| first.get(dot..));
    let amount_and_currency = cents.is_some_and(|cents| cents.starts_with('.'))
        && ends_in_digit(first)
        && is_currency
        && letters.count() == 3;
    days_and_hours || amount_and_currency
}

/// Rendered markdown at a terminal; piped, the markdown as written, for the agent or script
/// reading it.
pub(super) fn text_format() -> Format {
    if std::io::stdout().is_terminal() {
        Format::Styled(WideTables::Wrapped)
    } else {
        Format::Raw
    }
}

/// Markdown `text` with each line indented by `indent`: rendered and wrapped to `width` if
/// styled, as written if raw. No newline at the end.
pub(super) fn markdown_text(
    text: &str,
    width: Option<usize>,
    indent: &str,
    format: Format,
) -> RenderedText {
    match format {
        Format::Styled(wide_tables) => {
            let mut rendered = markdown::render(text, width, indent, wide_tables);
            rendered.trim_end();
            rendered
        }
        Format::Raw => indented(text, indent).into(),
    }
}

/// `text` as written, each line that is not blank indented by `indent`.
pub(super) fn indented(text: &str, indent: &str) -> String {
    text.trim_end()
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The date and the time of a timestamp in the local time zone.
pub(super) fn local_date_and_time(timestamp: jiff::Timestamp) -> (String, String) {
    let local = timestamp.to_zoned_datetime(jiff::tz::TimeZone::system());
    (
        local.strftime("%Y-%m-%d").to_string(),
        local.strftime("%H:%M").to_string(),
    )
}

/// Where a wrapped `↳` line of an item's header continues: under the text after `↳ `.
pub(super) const LINK_INDENT: &str = "    ";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_not_broken_within_a_duration_or_a_cost() {
        let filled = |line: &str, width| fill(line, Some(width), "");
        assert_eq!(
            filled("ran for 4d 13h in all", 10),
            "ran for\n4d 13h in\nall"
        );
        assert_eq!(
            filled("used 1,068.28 EUR so far", 13),
            "used\n1,068.28 EUR\nso far"
        );
        let bold = paint(theme::text_bold(), "4d 13h");
        assert_eq!(filled(&format!("ran {bold}"), 8), format!("ran\n{bold}"));
        // What only looks like one.
        assert_eq!(filled("sha 4d is new", 6), "sha 4d\nis new");
        assert_eq!(filled("v 1.20 THEN", 7), "v 1.20\nTHEN");
    }
}
