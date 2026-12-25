//! How `wf session watch` draws real transcripts: a read-only task whose first `wf comment`
//! failed inside a chained command and whose retry found its worktree gone, in ACP v1; and the
//! same two prompts to `claude-agent-acp` in v1 and in v2, with a subagent, the paths and the
//! account taken out.

use jiff::tz::TimeZone;
use wf_cli::transcript::{
    Block, CallContent, Format, Outcome, Printer, Session, Transcript, Verbosity, WideTables,
};
use wf_harness::TranscriptEntry;

const TRANSCRIPT: &str = include_str!("fixtures/transcript-ivnj5b.jsonl");

/// Two prompts to `claude-agent-acp`, with Haiku: read, edit and write a file, rename it with
/// Bash, have a subagent read it; then print a file with Bash.
const CLAUDE_V1: &str = include_str!("fixtures/transcript-claude-v1.jsonl");
const CLAUDE_V2: &str = include_str!("fixtures/transcript-claude-v2.jsonl");

fn entries(transcript: &str) -> impl Iterator<Item = TranscriptEntry> {
    transcript
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
}

fn render(width: usize, format: Format, verbosity: Verbosity) -> String {
    render_of(TRANSCRIPT, width, format, verbosity)
}

fn render_of(transcript: &str, width: usize, format: Format, verbosity: Verbosity) -> String {
    let mut printer = Printer::new("coder", width, format, verbosity, TimeZone::UTC);
    let mut out = String::new();
    for entry in entries(transcript) {
        out.push_str(&printer.render(&entry));
    }
    out.push_str(&printer.finish(Session::Ended));
    out
}

/// Styled output with its escape codes spelled out, so the snapshot shows where color goes.
fn visible(text: &str) -> String {
    text.replace('\x1b', "␛")
}

#[test]
fn abridged() {
    for width in [80, 120] {
        let styled = render(
            width,
            Format::Styled(WideTables::Wrapped),
            Verbosity::Abridged,
        );
        insta::assert_snapshot!(format!("abridged_{width}"), visible(&styled));
    }
}

#[test]
fn full() {
    for width in [80, 120] {
        let styled = render(width, Format::Styled(WideTables::Wrapped), Verbosity::Full);
        insta::assert_snapshot!(format!("full_{width}"), visible(&styled));
    }
}

#[test]
fn raw() {
    for width in [80, 120] {
        let raw = render(width, Format::Raw, Verbosity::Abridged);
        assert!(!raw.contains('\x1b') && !raw.contains('│'));
        insta::assert_snapshot!(format!("raw_{width}"), raw);
    }
}

#[test]
fn every_line_fits_the_width() {
    for width in [80, 120] {
        for verbosity in [Verbosity::Abridged, Verbosity::Full] {
            let raw = [TRANSCRIPT, CLAUDE_V1, CLAUDE_V2]
                .map(|transcript| render_of(transcript, width, Format::Raw, verbosity))
                .concat();
            for line in raw.lines() {
                assert!(
                    textwrap::core::display_width(line) <= width,
                    "wider than {width}: {line}"
                );
            }
        }
    }
}

#[test]
fn claude_in_v2() {
    for verbosity in [Verbosity::Abridged, Verbosity::Full] {
        let raw = render_of(CLAUDE_V2, 100, Format::Raw, verbosity);
        let name = match verbosity {
            Verbosity::Abridged => "claude_v2_abridged",
            Verbosity::Full => "claude_v2_full",
        };
        insta::assert_snapshot!(name, raw);
    }
}

/// Each turn: its calls, by name, with the files they changed and how they ended if not as
/// planned, then how the turn ended. A subagent is its calls in brackets.
fn turns(transcript: &str) -> Vec<Vec<String>> {
    let mut folded = Transcript::new();
    for entry in entries(transcript) {
        folded.push(&entry);
    }
    folded.end();
    let mut turns = vec![Vec::new()];
    for block in folded.blocks() {
        match block {
            Block::Call { .. } | Block::Subagent { .. } => {
                turns.last_mut().unwrap().push(outline(block));
            }
            Block::Footer { reason, .. } => {
                turns.last_mut().unwrap().push(format!("{reason:?}"));
                turns.push(Vec::new());
            }
            Block::Continues { .. }
            | Block::Domain { .. }
            | Block::Prompt { .. }
            | Block::Answer { .. }
            | Block::Prose { .. }
            | Block::Log(_)
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Changes { .. }
            | Block::Compaction(_)
            | Block::Notice { .. } => {}
        }
    }
    turns.pop();
    turns
}

fn outline(block: &Block) -> String {
    match block {
        Block::Call { call, outcome } => {
            let mut line = call.name.clone();
            for part in &call.content {
                if let CallContent::Edit(edit) = part {
                    line.push(' ');
                    line.push_str(&edit.label());
                }
            }
            match outcome {
                Outcome::Completed(_) => {}
                Outcome::Failed(_) => line.push_str(" failed"),
                Outcome::Denied | Outcome::Allowed | Outcome::Unfinished => {
                    line.push_str(" not run");
                }
            }
            line
        }
        Block::Subagent { blocks, .. } => {
            let calls: Vec<String> = blocks
                .iter()
                .filter(|block| matches!(block, Block::Call { .. }))
                .map(outline)
                .collect();
            format!("Subagent [{}]", calls.join(", "))
        }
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
        | Block::Notice { .. } => unreachable!("only calls and subagents"),
    }
}

/// The same turns and calls in both versions, with the same edits. Only the subagent differs: in
/// v1 an `Agent` call starts it, its calls mix into the turn, and it hands its report back with
/// a call of its own; in v2 it is a session of its own, which this one ran in the background and
/// which went idle in the next turn.
#[test]
fn claude_in_v2_makes_the_calls_it_makes_in_v1() {
    let v1 = turns(CLAUDE_V1);
    let v2 = turns(CLAUDE_V2);
    let made = [
        "Read",
        "Edit /repo/notes.txt",
        "Write /repo/hello.txt",
        "Bash",
    ];
    assert_eq!(
        v1,
        [
            [&made[..], &["Agent", "Read", "SubagentHandback", "EndTurn"]].concat(),
            vec!["Bash", "EndTurn"],
        ]
    );
    assert_eq!(
        v2,
        [
            [&made[..], &["EndTurn"]].concat(),
            vec!["Subagent [Read]", "Bash", "EndTurn"],
        ]
    );
}
