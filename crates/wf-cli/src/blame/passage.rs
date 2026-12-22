//! The passage of a transcript around one block of tool calls: what the agent said before it, the
//! calls, what they changed, and what it said next.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use anyhow::bail;
use jiff::Timestamp;
use wf_core::session::{ChangedFile, GitOid};

use crate::transcript::{Block, Reader, Thinking, Transcript, call_line};

/// A transcript read to its end, with where its snapshots are.
pub(crate) struct ReadTranscript {
    transcript: Transcript,
    /// When each snapshot was taken, by its tree; the first time, for a tree taken twice.
    taken: HashMap<GitOid, Timestamp>,
    /// The files some snapshot left out for their size.
    left_out: HashSet<String>,
}

/// A paragraph of the agent's text.
pub(crate) struct Said {
    pub(crate) kind: Thinking,
    pub(crate) text: String,
}

/// What a block of tool calls changed, as its snapshot records it.
#[derive(Clone, Copy)]
pub(crate) struct Changed<'a> {
    /// The index of the block among those of the transcript.
    pub(crate) block: usize,
    pub(crate) snapshot: GitOid,
    pub(crate) against: GitOid,
    pub(crate) files: &'a [ChangedFile],
}

pub(crate) struct Passage {
    pub(crate) snapshot: GitOid,
    pub(crate) at: Option<Timestamp>,
    /// What the agent said last before the calls.
    pub(crate) before: Vec<Said>,
    /// The calls of the block, a line each.
    pub(crate) calls: Vec<String>,
    pub(crate) files: Vec<ChangedFile>,
    /// What it said right after them.
    pub(crate) after: Vec<Said>,
}

impl ReadTranscript {
    pub(crate) fn open(path: &Path) -> anyhow::Result<Self> {
        let mut transcript = Transcript::new();
        let (mut taken, mut left_out) = (HashMap::new(), HashSet::new());
        for entry in Reader::open(path)?.read()?.entries {
            transcript.push(&entry);
            let Some(snapshot) = entry.message["snapshot"]
                .as_str()
                .and_then(|tree| tree.parse().ok())
            else {
                continue;
            };
            taken.entry(snapshot).or_insert(entry.at);
            left_out.extend(
                entry.message["left_out"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|path| path.as_str().map(str::to_owned)),
            );
        }
        // What is open will not be read on, so it is as finished as it gets here.
        transcript.end();
        Ok(Self {
            transcript,
            taken,
            left_out,
        })
    }

    pub(crate) fn has_snapshots(&self) -> bool {
        !self.taken.is_empty()
    }

    /// Whether a snapshot left out the file at `path` for its size.
    pub(crate) fn left_out(&self, path: &str) -> bool {
        self.left_out.contains(path)
    }

    /// The blocks of tool calls that changed files, the oldest first.
    pub(crate) fn changes(&self) -> impl DoubleEndedIterator<Item = Changed<'_>> {
        let blocks = self.transcript.blocks().iter().enumerate();
        blocks.filter_map(|(index, block)| match block {
            Block::Changes {
                snapshot,
                against,
                files,
            } => Some(Changed {
                block: index,
                snapshot: *snapshot,
                against: *against,
                files,
            }),
            Block::Prompt { .. }
            | Block::Answer { .. }
            | Block::Prose { .. }
            | Block::Call { .. }
            | Block::Log(_)
            | Block::Plan(_)
            | Block::Error { .. }
            | Block::Footer { .. }
            | Block::Subagent { .. } => None,
        })
    }

    /// The passage around the changes `changed`, one of [`ReadTranscript::changes`].
    pub(crate) fn passage(&self, changed: Changed<'_>) -> Passage {
        let blocks = self.transcript.blocks();
        let start = self.start(changed.block);
        let own_calls = blocks[..changed.block]
            .iter()
            .rposition(|block| matches!(block, Block::Changes { .. }))
            .map_or(start, |previous| start.max(previous + 1));
        let calls = blocks[own_calls..changed.block]
            .iter()
            .filter_map(|block| match block {
                Block::Call { call, .. } => Some(call_line(call)),
                Block::Subagent { title, .. } => Some(format!("Subagent  {title}")),
                Block::Prompt { .. }
                | Block::Answer { .. }
                | Block::Prose { .. }
                | Block::Log(_)
                | Block::Plan(_)
                | Block::Error { .. }
                | Block::Footer { .. }
                | Block::Changes { .. } => None,
            })
            .collect();
        Passage {
            snapshot: changed.snapshot,
            at: self.taken.get(&changed.snapshot).copied(),
            before: blocks[start..changed.block]
                .iter()
                .map_while(said)
                .collect(),
            calls,
            files: changed.files.to_vec(),
            after: blocks[changed.block + 1..].iter().map_while(said).collect(),
        }
    }

    /// Where the passage around the changes at `block` starts: at what the agent said last before
    /// the calls, within the turn.
    fn start(&self, block: usize) -> usize {
        let before = &self.transcript.blocks()[..block];
        let turn = before
            .iter()
            .rposition(|block| matches!(block, Block::Answer { .. }))
            .map_or(0, |answer| answer + 1);
        let is_said = |block: &Block| matches!(block, Block::Prose { .. });
        let Some(last) = before[turn..].iter().rposition(is_said) else {
            return turn;
        };
        before[turn..turn + last]
            .iter()
            .rposition(|block| !is_said(block))
            .map_or(turn, |other| turn + other + 1)
    }

    /// The blocks from the passage of the snapshot whose tree starts with `prefix` to the end of
    /// its turn.
    pub(crate) fn blocks_from(&self, prefix: &str) -> anyhow::Result<&[Block]> {
        let mut found = self
            .changes()
            .filter(|changed| changed.snapshot.to_string().starts_with(prefix));
        let Some(changed) = found.next() else {
            bail!("no block of the transcript has a snapshot {prefix}");
        };
        if found.any(|other| other.snapshot != changed.snapshot) {
            bail!("several snapshots of the transcript start with {prefix}; give more of it");
        }
        Ok(&self.transcript.blocks()[self.rest_of_turn(changed.block)])
    }

    fn rest_of_turn(&self, block: usize) -> Range<usize> {
        let blocks = self.transcript.blocks();
        let end = blocks[block..]
            .iter()
            .position(|block| matches!(block, Block::Prompt { .. }))
            .map_or(blocks.len(), |prompt| block + prompt);
        self.start(block)..end
    }
}

fn said(block: &Block) -> Option<Said> {
    match block {
        Block::Prose { kind, text, .. } => Some(Said {
            kind: *kind,
            text: text.trim().to_owned(),
        }),
        Block::Prompt { .. }
        | Block::Answer { .. }
        | Block::Call { .. }
        | Block::Log(_)
        | Block::Plan(_)
        | Block::Error { .. }
        | Block::Footer { .. }
        | Block::Changes { .. }
        | Block::Subagent { .. } => None,
    }
}
