//! What a tool call shows besides its title: the text it gave back and the files it changed, read
//! alike from the content of ACP v1 and v2.

use base64::Engine;
use serde_json::Value;
use similar::{ChangeTag, TextDiff};
use wf_vcs::diff::{Content, DiffLine, FileDiff, Hunk};

/// A part of what a call shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallContent {
    /// Text the tool gave back.
    Text(String),
    /// A file the call changed.
    Edit(FileEdit),
    /// The output of the agent's terminal with this id (v2), which takes the place of this part
    /// once the call is finished.
    Terminal(String),
}

/// What a call changed in one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEdit {
    /// The path the file has after the change; before it, for a file deleted.
    pub path: String,
    pub change: EditChange,
    /// The lines that changed: no hunks when only the name did, or when the agent gave no patch.
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditChange {
    Added,
    Deleted,
    Modified,
    Moved { from: String },
    Copied { from: String },
}

impl FileEdit {
    /// `src/lib.rs`, `old.rs → new.rs` for a move, with `(copy)` and `(binary)` where they apply.
    pub fn label(&self) -> String {
        let mut label = match &self.change {
            EditChange::Added | EditChange::Deleted | EditChange::Modified => self.path.clone(),
            EditChange::Moved { from } => format!("{from} → {}", self.path),
            EditChange::Copied { from } => format!("{from} → {} (copy)", self.path),
        };
        if self.content == Content::Binary {
            label.push_str(" (binary)");
        }
        label
    }

    /// The hunks of the lines that changed, if any did.
    pub fn hunks(&self) -> &[Hunk] {
        match &self.content {
            Content::Text(hunks) => hunks,
            Content::Binary => &[],
        }
    }
}

/// The parts of the `content` of a tool call, in either version; the parts that show nothing,
/// such as a reference to another session, are left out.
pub fn parse(content: &[Value]) -> Vec<CallContent> {
    content.iter().flat_map(parse_one).collect()
}

/// One item of the `content` of a tool call; a v2 diff of several files gives a part for each.
pub fn parse_one(item: &Value) -> Vec<CallContent> {
    match item["type"].as_str() {
        Some("content") => item["content"]["text"]
            .as_str()
            .map(|text| CallContent::Text(text.to_owned()))
            .into_iter()
            .collect(),
        Some("terminal") => item["terminalId"]
            .as_str()
            .map(|id| CallContent::Terminal(id.to_owned()))
            .into_iter()
            .collect(),
        Some("diff") if item["changes"].is_array() => structured_diff(item),
        Some("diff") => vec![CallContent::Edit(text_diff(item))],
        _ => Vec::new(),
    }
}

/// A v1 diff: the whole text of a file before and after.
fn text_diff(item: &Value) -> FileEdit {
    let path = item["path"].as_str().unwrap_or("?").to_owned();
    let old = item["oldText"].as_str();
    let new = item["newText"].as_str().unwrap_or("");
    let change = match old {
        None => EditChange::Added,
        Some(_) => EditChange::Modified,
    };
    FileEdit {
        path,
        change,
        content: Content::Text(hunks(old.unwrap_or(""), new)),
    }
}

/// The hunks between two texts, with a line of context around each change.
fn hunks(old: &str, new: &str) -> Vec<Hunk> {
    let diff = TextDiff::from_lines(old, new);
    diff.grouped_ops(1)
        .iter()
        .map(|group| Hunk {
            heading: String::new(),
            lines: group
                .iter()
                .flat_map(|operation| diff.iter_changes(operation))
                .map(|change| {
                    let text = change.value().trim_end_matches(['\n', '\r']).to_owned();
                    let number = |index: Option<usize>| {
                        index.map_or(0, |index| u32::try_from(index + 1).unwrap_or(u32::MAX))
                    };
                    match change.tag() {
                        ChangeTag::Equal => DiffLine::Context {
                            old: number(change.old_index()),
                            new: number(change.new_index()),
                            text,
                        },
                        ChangeTag::Insert => DiffLine::Added {
                            new: number(change.new_index()),
                            text,
                        },
                        ChangeTag::Delete => DiffLine::Removed {
                            old: number(change.old_index()),
                            text,
                        },
                    }
                })
                .collect(),
        })
        .collect()
}

/// A v2 diff: the files it changes, and a git patch of some or all of them.
fn structured_diff(item: &Value) -> Vec<CallContent> {
    let patched: Vec<FileDiff> = match item["patch"]["format"].as_str() {
        Some("git_patch") => wf_vcs::diff::parse(item["patch"]["text"].as_str().unwrap_or("")),
        _ => Vec::new(),
    };
    let changes = item["changes"].as_array().map_or(&[][..], Vec::as_slice);
    changes
        .iter()
        .map(|change| {
            let path = change["path"].as_str().unwrap_or("?").to_owned();
            let from = || change["oldPath"].as_str().unwrap_or("?").to_owned();
            let kind = match change["operation"].as_str() {
                Some("add") => EditChange::Added,
                Some("delete") => EditChange::Deleted,
                Some("move") => EditChange::Moved { from: from() },
                Some("copy") => EditChange::Copied { from: from() },
                _ => EditChange::Modified,
            };
            let content = if change["fileType"] == "binary" {
                Content::Binary
            } else {
                patch_of(&path, &patched, changes.len())
                    .map_or(Content::Text(Vec::new()), |diff| diff.content.clone())
            };
            CallContent::Edit(FileEdit {
                path,
                change: kind,
                content,
            })
        })
        .collect()
}

/// The file of the patch that is about `path`: the patch may name it relative to the top of the
/// repository, with git's `a/` and `b/` dropped. A patch of one file is about the only change.
fn patch_of<'a>(path: &str, patched: &'a [FileDiff], changes: usize) -> Option<&'a FileDiff> {
    patched
        .iter()
        .find(|diff| diff.path == path)
        .or_else(|| {
            patched
                .iter()
                .find(|diff| path.ends_with(&format!("/{}", diff.path)))
        })
        .or_else(|| (changes == 1 && patched.len() == 1).then(|| &patched[0]))
}

/// What a terminal printed, from its base64 bytes, with the line ends of a terminal made plain.
pub fn terminal_text(data: &str) -> String {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .unwrap_or_default();
    String::from_utf8_lossy(&bytes).replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn edits(item: Value) -> Vec<FileEdit> {
        parse_one(&item)
            .into_iter()
            .map(|part| match part {
                CallContent::Edit(edit) => edit,
                other @ (CallContent::Text(_) | CallContent::Terminal(_)) => {
                    panic!("not an edit: {other:?}")
                }
            })
            .collect()
    }

    fn marked(edit: &FileEdit) -> Vec<String> {
        edit.hunks()
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .map(|line| format!("{}{}", line.marker(), line.text()))
            .collect()
    }

    #[test]
    fn a_v1_diff_and_a_v2_patch_of_the_same_change_have_the_same_lines() {
        let v1 = edits(json!({
            "type": "diff", "path": "/repo/notes.txt",
            "oldText": "alpha\nbeta\ngamma\ndelta\n", "newText": "alpha\nBETA\ngamma\ndelta\n",
        }));
        let v2 = edits(json!({
            "type": "diff",
            "changes": [{"operation": "modify", "path": "/repo/notes.txt", "fileType": "text"}],
            "patch": {"format": "git_patch", "text": "diff --git a/notes.txt b/notes.txt\n--- a/notes.txt\n+++ b/notes.txt\n@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma\n"},
        }));
        assert_eq!(marked(&v1[0]), [" alpha", "-beta", "+BETA", " gamma"]);
        assert_eq!(marked(&v1[0]), marked(&v2[0]));
        assert_eq!(v1[0].label(), v2[0].label());
    }

    #[test]
    fn a_move_a_copy_and_a_binary_change_have_no_lines() {
        let edits = edits(json!({
            "type": "diff",
            "changes": [
                {"operation": "move", "oldPath": "/repo/a.txt", "path": "/repo/b.txt"},
                {"operation": "copy", "oldPath": "/repo/b.txt", "path": "/repo/c.txt"},
                {"operation": "delete", "path": "/repo/blob.bin", "fileType": "binary"},
            ],
        }));
        let labels: Vec<String> = edits.iter().map(FileEdit::label).collect();
        assert_eq!(
            labels,
            [
                "/repo/a.txt → /repo/b.txt",
                "/repo/b.txt → /repo/c.txt (copy)",
                "/repo/blob.bin (binary)",
            ]
        );
        assert!(edits.iter().all(|edit| edit.hunks().is_empty()));
    }

    #[test]
    fn terminal_output_is_decoded_with_plain_line_ends() {
        assert_eq!(terminal_text("YWxwaGENCkJFVEE="), "alpha\nBETA");
    }
}
