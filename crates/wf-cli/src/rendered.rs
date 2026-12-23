//! Text rendered for a terminal, with which of its lines are tables: the dashboard scrolls those
//! sideways, and cannot tell them from the drawn text.

use std::fmt;
use std::ops::Range;

/// Lines of text with escape codes for their styles, and the tables among them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedText {
    text: String,
    tables: Vec<TableLines>,
}

/// Where a table is in a text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableLines {
    pub lines: Range<usize>,
    /// The columns left of the table that are not part of it: the indent, the bars of quotes.
    pub indent: usize,
    /// The columns of its widest line, without the indent.
    pub width: usize,
}

impl TableLines {
    /// The table in a text with `lines` more lines above it.
    pub fn moved_down(&self, lines: usize) -> Self {
        Self {
            lines: self.lines.start + lines..self.lines.end + lines,
            ..self.clone()
        }
    }
}

impl RenderedText {
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn into_string(self) -> String {
        self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// The tables, from the top.
    pub fn tables(&self) -> &[TableLines] {
        &self.tables
    }

    /// Adds text that has no table.
    pub fn push_str(&mut self, text: &str) {
        self.text.push_str(text);
    }

    /// Adds `other`, which starts on a line of its own if it has a table.
    pub fn push(&mut self, other: RenderedText) {
        let above = self.line_breaks();
        self.tables
            .extend(other.tables.iter().map(|table| table.moved_down(above)));
        self.text.push_str(&other.text);
    }

    /// Adds the lines of a table, each with what goes left of it, `indent` columns wide.
    pub fn push_table(&mut self, lines: &[(String, String)], indent: usize) {
        let start = self.line_breaks();
        let mut width = 0;
        for (left, line) in lines {
            width = width.max(crate::text::display_width(line));
            self.text.push_str(left);
            self.text.push_str(line);
            self.text.push('\n');
        }
        self.tables.push(TableLines {
            lines: start..start + lines.len(),
            indent,
            width,
        });
    }

    /// Drops the blank lines and spaces at the end.
    pub fn trim_end(&mut self) {
        self.text.truncate(self.text.trim_end().len());
        // The last row of a table can be blank.
        let lines = self.text.lines().count();
        for table in &mut self.tables {
            table.lines.end = table.lines.end.min(lines);
        }
    }

    /// Each line as `line` makes it, which puts `indent` columns left of it.
    pub fn indented(&self, indent: usize, line: impl Fn(&str) -> String) -> Self {
        let mut text = String::new();
        for each in self.text.lines() {
            text.push_str(&line(each));
            text.push('\n');
        }
        let tables = self
            .tables
            .iter()
            .map(|table| TableLines {
                indent: table.indent + indent,
                ..table.clone()
            })
            .collect();
        Self { text, tables }
    }

    fn line_breaks(&self) -> usize {
        self.text.matches('\n').count()
    }
}

impl From<String> for RenderedText {
    fn from(text: String) -> Self {
        Self {
            text,
            tables: Vec::new(),
        }
    }
}

impl fmt::Write for RenderedText {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push_str(text);
        Ok(())
    }
}
