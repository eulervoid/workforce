//! Why a line is there, or where a commit came from, as `wf blame` shows it.

use jiff::Timestamp;
use serde::Serialize;
use wf_core::id::{SessionId, TaskId};
use wf_core::session::ChangedFile;

use super::StepRefView;

#[derive(Serialize)]
pub struct BlameView {
    pub file: String,
    pub line: u32,
    pub text: String,
    /// The commit that wrote the line; `None` while no commit has it.
    pub commit: Option<LineCommitView>,
    pub origin: OriginView,
    /// The task the line was written for, when the log knows it.
    pub task: Option<BlamedTaskView>,
    /// The work sessions of the task that may have written the line, the oldest first: the one that
    /// wrote it alone, once it is known.
    pub sessions: Vec<BlamedSessionView>,
    /// The passage of the transcript where the line was written; `None` when it was not found.
    pub passage: Option<PassageView>,
    /// The sessions whose transcripts were searched without finding it, or could not be, the
    /// newest first. A line found may have been written again in one that could not be.
    pub not_found_in: Vec<NotFoundView>,
}

/// Where a commit came from.
#[derive(Serialize)]
pub struct CommitOriginView {
    pub commit: BlamedCommitView,
    pub origin: OriginView,
    /// The task the commit was made for, when the log knows it.
    pub task: Option<BlamedTaskView>,
    /// The work sessions of the task that may have made it, the oldest first.
    pub sessions: Vec<BlamedSessionView>,
}

/// The commit that wrote a line.
#[derive(Serialize)]
pub struct LineCommitView {
    #[serde(flatten)]
    pub commit: BlamedCommitView,
    /// The path the file had in the commit.
    pub path: String,
}

#[derive(Serialize)]
pub struct BlamedCommitView {
    pub id: String,
    pub summary: String,
    pub author: String,
    pub at: Timestamp,
}

/// How a commit came in, which says how far wf can tell why it was made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OriginView {
    /// No commit has the line yet.
    Uncommitted,
    /// It is on the branch of the task, which is not merged yet.
    InProgress,
    /// It came in with the work of the task, merged as `merge`.
    Merged { merge: String },
    /// The commit is the merge of the task, so what it changed is not from the work it merged.
    ChangedByMerge { merge: String },
    /// A target has the commit, but no merge of a task brought it in: it was made outside wf.
    OutsideWf,
    /// No target and no branch of a task has the commit on this device.
    NotInTarget,
    /// The commit came in right before `merge`, of `task`, and may be one of its commits
    /// rebased, but the work that was reviewed is not on this device to compare it with.
    MaybeRebased { task: TaskId, merge: String },
}

#[derive(Serialize)]
pub struct BlamedTaskView {
    pub id: TaskId,
    pub title: String,
    pub state: String,
    pub archived: bool,
}

#[derive(Serialize)]
pub struct BlamedSessionView {
    pub id: SessionId,
    /// The agent with its session, such as `@ada/coder/7c2k`.
    pub label: String,
    /// What it wrote on the task, the oldest first.
    pub reports: Vec<ReportView>,
}

#[derive(Serialize)]
pub struct ReportView {
    pub comment: String,
    pub kind: ReportKind,
    pub step: Option<StepRefView>,
    pub at: Timestamp,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportKind {
    Report,
    /// The note the session ended with.
    Note,
}

#[derive(Serialize)]
pub struct PassageView {
    pub session: SessionId,
    /// The tree of the snapshot that has the line first.
    pub snapshot: String,
    pub at: Option<Timestamp>,
    /// The file has the text of the line more than once, and the lines around it chose this
    /// passage.
    pub likely: bool,
    pub before: Vec<SaidView>,
    pub calls: Vec<String>,
    pub files: Vec<ChangedFile>,
    pub after: Vec<SaidView>,
    /// The command that shows the transcript from there on.
    pub open: String,
}

#[derive(Serialize)]
pub struct SaidView {
    pub kind: SaidKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SaidKind {
    Message,
    Thought,
}

#[derive(Serialize)]
pub struct NotFoundView {
    pub session: SessionId,
    pub label: String,
    /// The name of the device the session ran on.
    pub device: String,
    #[serde(flatten)]
    pub why: WhyNotFound,
}

/// Why the transcript of a session does not tell where the line was written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "why", rename_all = "snake_case")]
pub enum WhyNotFound {
    /// None of its snapshots brought the line in.
    NotWritten,
    /// Several of its blocks wrote a line like it, and nothing tells them apart.
    Undecided,
    /// It has no snapshots, as one from before snapshots were taken.
    NoSnapshots,
    /// The file is larger than snapshots take.
    LeftOut,
    /// Its device has no transcript of it.
    NoTranscript,
    /// It ran on another device, which only the daemon can ask, and none runs here.
    NoDaemon,
    /// Its device could not be asked.
    NoAnswer { reason: String },
    /// The changes of some of its blocks could not be read.
    Unreadable { reason: String },
}
