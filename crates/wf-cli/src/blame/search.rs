//! Which block of tool calls wrote a line: found by the text of the line in what each block
//! changed, from the newest block back. Commits are rebased when work is submitted, so no commit
//! id leads there. Pure: the caller reads the diffs.

use wf_core::session::{ChangedFile, FileChange};
use wf_vcs::CommittedLine;
use wf_vcs::diff::{Content, DiffLine, FileDiff};

/// A search for the block that wrote one line. `P` is where a block is.
pub(super) struct Search<P> {
    /// The file as the commit of the line has it, each line without white space.
    file: Vec<String>,
    index: usize,
    /// The path of the file before the blocks taken so far.
    path: String,
    /// The best block so far for a line whose text the file has more than once, and how many
    /// blocks added that text.
    alike: Option<Alike<P>>,
    /// For a line whose text the file has once: the block that wrote it, or as long as none did,
    /// the newest that moved it within the file.
    wrote: Option<P>,
}

struct Alike<P> {
    place: P,
    /// How many lines around it are those around the line searched for.
    around: usize,
    blocks: usize,
}

/// What a search came to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Outcome<P> {
    /// The block at this place wrote the line.
    Wrote(P),
    /// The text of the line is in the file more than once, and the lines around it say it was the
    /// block at this place.
    WroteLikely(P),
    /// The text of the line is in the file more than once, and several blocks added it with none
    /// of the lines around it.
    Undecided,
    NoBlock,
}

/// Whether the search goes on to older blocks.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Next {
    Older,
    Stop,
}

/// `text` without white space, as `git blame -w` compares lines: indenting a line does not write
/// it.
fn bare(text: &str) -> String {
    text.split_whitespace().collect()
}

impl<P> Search<P> {
    pub(super) fn new(line: &CommittedLine) -> Self {
        Self {
            file: line.file.iter().map(|line| bare(line)).collect(),
            index: line.index,
            path: line.path.clone(),
            alike: None,
            wrote: None,
        }
    }

    pub(super) fn path(&self) -> &str {
        &self.path
    }

    /// How often the file has the text of the line.
    fn occurrences(&self) -> usize {
        let text = &self.file[self.index];
        self.file.iter().filter(|line| *line == text).count()
    }

    /// Whether a block that changed `files` can have written the line, so that its diff is worth
    /// reading.
    pub(super) fn concerns(&self, files: &[ChangedFile]) -> bool {
        files.iter().any(|file| {
            file.path == self.path
                && match file.change {
                    FileChange::Renamed { .. } => true,
                    FileChange::Added | FileChange::Modified => file.added > 0,
                    FileChange::Deleted => false,
                }
        })
    }

    /// Takes in what the block at `place`, older than those before, changed.
    pub(super) fn take(&mut self, files: &[FileDiff], place: P) -> Next {
        let Some(file) = files.iter().find(|file| file.path == self.path) else {
            return Next::Older;
        };
        if let FileChange::Renamed { from } = &file.change {
            self.path = from.clone();
        }
        let Content::Text(hunks) = &file.content else {
            return Next::Older;
        };
        let text = &self.file[self.index];
        let (mut added, mut removed) = (0, 0);
        let mut around = 0;
        for hunk in hunks {
            // The lines of the hunk as the block left them, and whether it added them.
            let mut after = Vec::new();
            for line in &hunk.lines {
                match line {
                    DiffLine::Context { text, .. } => after.push((bare(text), false)),
                    DiffLine::Added { text, .. } => after.push((bare(text), true)),
                    DiffLine::Removed { text: line, .. } => {
                        removed += usize::from(bare(line) == *text)
                    }
                }
            }
            for (index, _) in after
                .iter()
                .enumerate()
                .filter(|(_, (line, is_added))| *is_added && line == text)
            {
                added += 1;
                around = around.max(self.lines_around(&after, index));
            }
        }
        if added == 0 {
            return Next::Older;
        }
        if self.occurrences() == 1 {
            if added > removed {
                self.wrote = Some(place);
                return Next::Stop;
            }
            self.wrote.get_or_insert(place);
            return Next::Older;
        }
        match &mut self.alike {
            Some(alike) => {
                alike.blocks += 1;
                if around > alike.around {
                    (alike.place, alike.around) = (place, around);
                }
            }
            None => {
                self.alike = Some(Alike {
                    place,
                    around,
                    blocks: 1,
                });
            }
        }
        Next::Older
    }

    /// How many lines right above and below `index` of `after` are those around the line.
    fn lines_around(&self, after: &[(String, bool)], index: usize) -> usize {
        let above = after[..index]
            .iter()
            .rev()
            .zip(self.file[..self.index].iter().rev())
            .take_while(|((line, _), wanted)| line == *wanted)
            .count();
        let below = after[index + 1..]
            .iter()
            .zip(&self.file[self.index + 1..])
            .take_while(|((line, _), wanted)| line == *wanted)
            .count();
        above + below
    }

    pub(super) fn finish(self) -> Outcome<P> {
        match (self.wrote, self.alike) {
            (Some(place), _) => Outcome::Wrote(place),
            (None, Some(alike)) if alike.around == 0 && alike.blocks > 1 => Outcome::Undecided,
            (None, Some(alike)) => Outcome::WroteLikely(alike.place),
            (None, None) => Outcome::NoBlock,
        }
    }
}

#[cfg(test)]
mod tests {
    use wf_core::session::{CommitId, GitOid};

    use super::*;

    /// Line `number`, from 1, of a file `a.rs` that reads `file`.
    fn line(file: &str, number: usize) -> CommittedLine {
        CommittedLine {
            commit: CommitId::Git(GitOid::from_bytes([1; 20])),
            author: "@ada/coder".into(),
            author_time: 0,
            summary: "write it".into(),
            path: "a.rs".into(),
            file: file.lines().map(str::to_owned).collect(),
            index: number - 1,
        }
    }

    /// What a block changed in `a.rs`: one hunk with these lines, each after its marker.
    fn block(lines: &str) -> Vec<FileDiff> {
        diff("--- a/a.rs\n+++ b/a.rs", lines)
    }

    fn diff(header: &str, lines: &str) -> Vec<FileDiff> {
        let count = |markers: [char; 2]| {
            lines
                .lines()
                .filter(|line| line.starts_with(markers))
                .count()
        };
        wf_vcs::diff::parse(&format!(
            "diff --git a/a.rs b/a.rs\n{header}\n@@ -1,{} +1,{} @@\n{lines}\n",
            count([' ', '-']),
            count([' ', '+']),
        ))
    }

    /// The outcome of a search through `blocks`, the oldest first, each known by its number.
    fn search(line: &CommittedLine, blocks: &[Vec<FileDiff>]) -> Outcome<usize> {
        let mut search = Search::new(line);
        for (number, files) in blocks.iter().enumerate().rev() {
            let changed: Vec<ChangedFile> = files.iter().map(FileDiff::changed).collect();
            if search.concerns(&changed) && search.take(files, number) == Next::Stop {
                break;
            }
        }
        search.finish()
    }

    #[test]
    fn a_line_removed_and_written_again_is_from_the_block_from_which_on_it_is_there() {
        let line = line("one\ntwo\nthree", 2);
        let blocks = [
            block("+one\n+two"),
            block(" one\n-two"),
            block(" one\n+two"),
            block(" two\n+three"),
        ];
        assert_eq!(search(&line, &blocks), Outcome::Wrote(2));
        assert_eq!(search(&line, &blocks[..2]), Outcome::Wrote(0));
        assert_eq!(search(&line, &blocks[3..]), Outcome::NoBlock);
    }

    #[test]
    fn moving_or_indenting_a_line_does_not_write_it() {
        let line = line("if x {\n    two\n}", 2);
        let blocks = [
            block("+two\n+one"),
            block("-two\n+if x {\n+    two\n+}"),
            block("-    two\n one\n+    two"),
        ];
        assert_eq!(search(&line, &blocks), Outcome::Wrote(0));
        // Nothing of the task wrote it: the newest block that moved it put it where it is.
        assert_eq!(search(&line, &blocks[1..]), Outcome::Wrote(1));
    }

    #[test]
    fn a_line_is_followed_through_a_rename_of_its_file() {
        let line = line("one\ntwo", 1);
        let written = diff("--- /dev/null\n+++ b/old.rs", "+one");
        let renamed = diff(
            "rename from old.rs\nrename to a.rs\n--- a/old.rs\n+++ b/a.rs",
            " one\n+two",
        );
        assert_eq!(
            search(&line, &[written.clone(), renamed]),
            Outcome::Wrote(0)
        );
        assert_eq!(search(&line, &[written]), Outcome::NoBlock);
    }

    #[test]
    fn of_lines_that_read_alike_the_one_with_the_same_lines_around_it_is_taken() {
        let file = "fn a() {\n    a\n}\nfn b() {\n    b\n}";
        let blocks = [
            block("+fn a() {\n+    a\n+}"),
            block(" }\n+fn b() {\n+    b\n+}"),
            block("+struct C {\n+    c\n+}"),
        ];
        assert_eq!(search(&line(file, 3), &blocks), Outcome::WroteLikely(0));
        assert_eq!(search(&line(file, 6), &blocks), Outcome::WroteLikely(1));
        let elsewhere = [block("+x\n+}\n+x"), block("+y\n+}\n+y")];
        assert_eq!(search(&line(file, 3), &elsewhere), Outcome::Undecided);
    }
}
