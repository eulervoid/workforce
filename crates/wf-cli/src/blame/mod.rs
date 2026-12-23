//! `wf blame`: from a line of code, or a commit, to the task it was written for, the reports of the session
//! that wrote it and the passage of its transcript. All of it is computed when asked, from git,
//! the log, and the transcripts and snapshots on the device of each session.

mod passage;
mod search;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use wf_core::event::{CommentKind, EventBody};
use wf_core::hlc::Hlc;
use wf_core::id::{CommentId, HashId, SessionId, TaskId};
use wf_core::identity::DeviceKey;
use wf_core::item::Task;
use wf_core::policy::BranchName;
use wf_core::remedy::Remedy;
use wf_core::session::{CommitId, GitOid, Session, SessionRole};
use wf_core::state::State;
use wf_daemon::proto::{ChangesDiff, TranscriptCopy};
use wf_net::ChangesAnswer;
use wf_vcs::diff::FileDiff;
use wf_vcs::{Arrival, BlamedLine, CommitSummary, CommittedLine, GitCli, VcsError};

use crate::cli::FileLine;
use crate::report::advised;
use crate::session::transcript_path;
use crate::transcript::Thinking;
use crate::view::{
    BlameView, BlamedCommitView, BlamedSessionView, BlamedTaskView, CommitOriginView,
    LineCommitView, NotFoundView, OriginView, PassageView, ReportKind, ReportView, SaidKind,
    SaidView, WhyNotFound, timestamp, timestamp_ms,
};
use crate::workspace::Workspace;
pub(crate) use passage::ReadTranscript;
use passage::{Passage, Said};
use search::{Next, Outcome, Search};

/// How long the device of a session may send nothing of its transcript: longer than the daemon
/// tries to reach a device.
const COPY_TIMEOUT: Duration = Duration::from_secs(60);
const COPY_INTERVAL: Duration = Duration::from_millis(100);

/// What a commit came in with.
enum Origin {
    InProgress {
        task: TaskId,
    },
    Merged {
        task: TaskId,
        merge: CommitId,
        at: Hlc,
    },
    ChangedByMerge {
        task: TaskId,
        merge: CommitId,
        at: Hlc,
    },
    OutsideWf,
    NotInTarget,
    MaybeRebased {
        task: TaskId,
        merge: CommitId,
    },
}

impl Origin {
    fn task(&self) -> Option<TaskId> {
        match self {
            Self::InProgress { task }
            | Self::Merged { task, .. }
            | Self::ChangedByMerge { task, .. } => Some(*task),
            Self::OutsideWf | Self::NotInTarget | Self::MaybeRebased { .. } => None,
        }
    }

    fn view(&self) -> OriginView {
        match self {
            Self::InProgress { .. } => OriginView::InProgress,
            Self::Merged { merge, .. } => OriginView::Merged {
                merge: merge.to_string(),
            },
            Self::ChangedByMerge { merge, .. } => OriginView::ChangedByMerge {
                merge: merge.to_string(),
            },
            Self::OutsideWf => OriginView::OutsideWf,
            Self::NotInTarget => OriginView::NotInTarget,
            Self::MaybeRebased { task, merge } => OriginView::MaybeRebased {
                task: *task,
                merge: merge.to_string(),
            },
        }
    }
}

/// Why the line `at` names, of the file as it is in the checkout around `directory`, is there.
pub(crate) fn blame(
    workspace: &Workspace,
    directory: &Path,
    at: &FileLine,
) -> anyhow::Result<BlameView> {
    let state = workspace.state();
    let line = match wf_vcs::blame_line(directory, &at.file, at.line.get())? {
        BlamedLine::Uncommitted { text } => {
            return Ok(BlameView {
                file: at.file.display().to_string(),
                line: at.line.get(),
                text,
                commit: None,
                origin: OriginView::Uncommitted,
                task: None,
                sessions: Vec::new(),
                passage: None,
                not_found_in: Vec::new(),
            });
        }
        BlamedLine::Committed(line) => line,
    };
    let origin = origin(workspace, directory, line.commit)?;
    let task = task_of(state, &origin);
    let mut sessions = task.map_or_else(Vec::new, |task| work_sessions(state, task, &origin));
    let searched = match origin {
        Origin::Merged { task, .. } | Origin::InProgress { task } => {
            Searches::new(workspace, task).search(&line, &sessions)
        }
        // The line is not from a session, or from none the log tells.
        Origin::ChangedByMerge { .. }
        | Origin::OutsideWf
        | Origin::NotInTarget
        | Origin::MaybeRebased { .. } => Searched::default(),
    };
    if let Some(passage) = &searched.passage {
        sessions.retain(|session| session.id() == passage.session);
    }
    Ok(BlameView {
        file: at.file.display().to_string(),
        line: at.line.get(),
        text: line.text().to_owned(),
        commit: Some(LineCommitView {
            commit: commit_view(
                line.commit,
                CommitSummary {
                    summary: line.summary.clone(),
                    author: line.author.clone(),
                    author_time: line.author_time,
                },
            ),
            path: line.path.clone(),
        }),
        origin: origin.view(),
        task: task.map(task_view),
        sessions: match task {
            Some(task) => session_views(workspace, task, &sessions)?,
            None => Vec::new(),
        },
        passage: searched.passage,
        not_found_in: searched.not_found_in,
    })
}

/// What the commit `revision` names came in with: in the checkout around `directory`, or in wf's
/// repository when the checkout does not have it.
pub(crate) fn blame_commit(
    workspace: &Workspace,
    directory: &Path,
    revision: &str,
) -> anyhow::Result<CommitOriginView> {
    let state = workspace.state();
    let mut found = None;
    for git in [GitCli::open(directory)?, workspace.repository()?] {
        if let Some(commit) = git.find_commit(revision)? {
            found = Some((commit, git.commit_summary(commit)?));
            break;
        }
    }
    let Some((commit, summary)) = found else {
        return Err(advised(
            format!("`{revision}` names no commit, here or in wf's repository"),
            Remedy::new("give a commit, or a file and a line, such as `src/main.rs:42`"),
        ));
    };
    let origin = origin(workspace, directory, commit)?;
    let task = task_of(state, &origin);
    Ok(CommitOriginView {
        commit: commit_view(commit, summary),
        origin: origin.view(),
        task: task.map(task_view),
        sessions: match task {
            Some(task) => session_views(workspace, task, &work_sessions(state, task, &origin))?,
            None => Vec::new(),
        },
    })
}

fn task_of<'a>(state: &'a State, origin: &Origin) -> Option<&'a Task> {
    state.task_including_archived(origin.task()?)
}

/// The sessions of `task` that can have written what came in with `origin`, the oldest first.
fn work_sessions<'a>(state: &'a State, task: &Task, origin: &Origin) -> Vec<&'a Session> {
    let mut sessions: Vec<_> = state
        .sessions_of(task.id())
        .filter(|session| session.role() == SessionRole::Work)
        .filter(|session| match origin {
            Origin::Merged { at, .. } | Origin::ChangedByMerge { at, .. } => {
                session.started().hlc < *at
            }
            Origin::InProgress { .. }
            | Origin::OutsideWf
            | Origin::NotInTarget
            | Origin::MaybeRebased { .. } => true,
        })
        .collect();
    sessions.sort_by_key(|session| session.started());
    sessions
}

fn commit_view(id: CommitId, commit: CommitSummary) -> BlamedCommitView {
    BlamedCommitView {
        id: id.to_string(),
        summary: commit.summary,
        author: commit.author,
        at: timestamp_ms(u64::try_from(commit.author_time).unwrap_or(0) * 1000),
    }
}

fn task_view(task: &Task) -> BlamedTaskView {
    BlamedTaskView {
        id: task.id(),
        title: task.title().to_owned(),
        state: task.state().name().to_owned(),
        archived: task.item().archived_at().is_some(),
    }
}

/// What `commit` came in with, as the log and wf's repository tell. The branches of tasks are
/// looked for in the checkout around `directory` too: the agent of a session has commits there
/// that wf's repository does not have yet.
fn origin(workspace: &Workspace, directory: &Path, commit: CommitId) -> anyhow::Result<Origin> {
    let state = workspace.state();
    let git = workspace.repository()?;
    let mut arrivals = Vec::new();
    for target in targets(state) {
        let head = match git.branch_head(target.as_str()) {
            Ok(head) => head,
            // Not on this device, or removed after its last task.
            Err(VcsError::NoBranch(_)) => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(arrival) = git.arrival(commit, head)? {
            arrivals.push((target, arrival));
        }
    }
    // Where the commit was made on a target itself, a merge that has it in another target only
    // carried it there, as that of a task that took `main` into `release`.
    if arrivals.iter().any(|(_, arrival)| arrival.is_on_line()) {
        arrivals.retain(|(_, arrival)| arrival.is_on_line());
    }
    let merges = merges(state);
    let origins = arrivals
        .iter()
        .map(|(target, arrival)| origin_in_target(&git, &merges, commit, target, arrival))
        .collect::<anyhow::Result<Vec<_>>>()?;
    // Of the merges of tasks that have it, the first brought it in and later ones carried it on.
    let origin = origins.into_iter().min_by_key(|origin| match origin {
        Origin::Merged { at, .. } | Origin::ChangedByMerge { at, .. } => (0, Some(*at)),
        Origin::MaybeRebased { .. } => (1, None),
        Origin::InProgress { .. } | Origin::OutsideWf | Origin::NotInTarget => (2, None),
    });
    if let Some(origin) = origin {
        return Ok(origin);
    }
    let tasks = || state.tasks().map(|task| task.id());
    let on_branch = match git.task_with_commit(commit, tasks())? {
        Some(task) => Some(task),
        None => GitCli::open(directory)?.task_with_commit(commit, tasks())?,
    };
    Ok(on_branch.map_or(Origin::NotInTarget, |task| Origin::InProgress { task }))
}

/// Every branch that work goes into or went into.
fn targets(state: &State) -> BTreeSet<&BranchName> {
    // A merge found landed already is no move of its target, so the log may name that only there.
    let merged_into = state
        .tasks()
        .filter_map(|task| state.task_including_archived(task.id()))
        .flat_map(|task| task.merges().map(|merge| &merge.target));
    state.targets().into_keys().chain(merged_into).collect()
}

/// What `commit` came into `target` with.
fn origin_in_target(
    git: &GitCli,
    merges: &[MergedTask],
    commit: CommitId,
    target: &BranchName,
    arrival: &Arrival,
) -> anyhow::Result<Origin> {
    let on_line = |merged: &&MergedTask| arrival.line().contains(&merged.commit);
    // A merge brought in what it has and the target did not have before.
    let brought_in_by = merges
        .iter()
        .filter(|merged| merged.target == target || on_line(merged))
        .filter(|merged| {
            let before = merged.onto.or_else(|| arrival.first_parent(merged.commit));
            arrival.is_in(merged.commit) && before.is_none_or(|before| !arrival.is_in(before))
        })
        .min_by_key(|merged| merged.at);
    if let Some(merged) = brought_in_by {
        // Work that landed as its commits may end with a merge the agent made.
        let made_by_merging = merged.commit == commit && merged.reviewed != commit;
        return Ok(if made_by_merging && git.is_merge(commit)? {
            Origin::ChangedByMerge {
                task: merged.task,
                merge: commit,
                at: merged.at,
            }
        } else {
            merged.origin()
        });
    }
    if !arrival.is_on_line() {
        // A merge that is not of a task.
        return Ok(Origin::OutsideWf);
    }
    // Where the log does not say what a merge went onto, as for a pull request the origin rebased,
    // it names the last commit alone, and those before it are told by the work that was reviewed.
    let next = arrival
        .line()
        .iter()
        .find_map(|later| merges.iter().find(|merged| merged.commit == *later));
    let Some(merged) = next else {
        return Ok(Origin::OutsideWf);
    };
    if merged.onto.is_some() || git.is_merge(merged.commit)? {
        return Ok(Origin::OutsideWf);
    }
    if git.find_commit(&merged.reviewed.to_string())?.is_none() {
        return Ok(Origin::MaybeRebased {
            task: merged.task,
            merge: merged.commit,
        });
    }
    Ok(if git.is_rebased_from(commit, merged.reviewed)? {
        merged.origin()
    } else {
        Origin::OutsideWf
    })
}

/// The merge of a task, by what the log records.
struct MergedTask<'a> {
    task: TaskId,
    reviewed: CommitId,
    /// The last commit the target got for it.
    commit: CommitId,
    target: &'a BranchName,
    /// Where the target was before, when the daemon merged it.
    onto: Option<CommitId>,
    at: Hlc,
}

impl MergedTask<'_> {
    fn origin(&self) -> Origin {
        Origin::Merged {
            task: self.task,
            merge: self.commit,
            at: self.at,
        }
    }
}

/// The merges the log records, archived tasks' too.
fn merges(state: &State) -> Vec<MergedTask<'_>> {
    state
        .tasks()
        .filter_map(|task| state.task_including_archived(task.id()))
        .flat_map(|task| {
            task.merges().map(|merge| MergedTask {
                task: task.id(),
                reviewed: merge.reviewed,
                commit: merge.commit,
                target: &merge.target,
                onto: merge.onto,
                at: merge.merged_at(),
            })
        })
        .collect()
}

/// What `sessions` reported on `task`: their comments, but not what they asked.
fn session_views(
    workspace: &Workspace,
    task: &Task,
    sessions: &[&Session],
) -> anyhow::Result<Vec<BlamedSessionView>> {
    let state = workspace.state();
    let events = workspace.item_events(&[task.id().into()])?;
    let texts: HashMap<CommentId, &str> = events
        .iter()
        .filter_map(|event| {
            let EventBody::Commented(comment) = &event.content.body else {
                return None;
            };
            Some((CommentId::from(event.id()), comment.text.as_str()))
        })
        .collect();
    let body = task.body();
    Ok(sessions
        .iter()
        .map(|session| {
            let note = session.ended().and_then(|ended| ended.because);
            let mut reports: Vec<_> = task
                .item()
                .comments()
                .iter()
                .filter(|(_, comment)| {
                    comment.session() == Some(session.id()) && comment.kind == CommentKind::Plain
                })
                .collect();
            reports.sort_by_key(|(id, comment)| (comment.at, **id));
            BlamedSessionView {
                id: session.id(),
                label: state.actor_label(&session.actor()),
                reports: reports
                    .into_iter()
                    .map(|(id, comment)| ReportView {
                        comment: id.short(),
                        kind: if note == Some(*id) {
                            ReportKind::Note
                        } else {
                            ReportKind::Report
                        },
                        step: comment.step.map(|step| crate::view::step_ref(&body, step)),
                        at: timestamp(comment.at),
                        text: texts.get(id).copied().unwrap_or_default().to_owned(),
                    })
                    .collect(),
            }
        })
        .collect())
}

/// What the search through the transcripts of a task's sessions came to.
#[derive(Default)]
struct Searched {
    passage: Option<PassageView>,
    not_found_in: Vec<NotFoundView>,
}

/// The searches of one `wf blame` through the sessions of `task`.
struct Searches<'a> {
    workspace: &'a Workspace,
    task: TaskId,
    /// The devices that did not answer, and why, so that each is waited for once.
    silent: HashMap<DeviceKey, String>,
}

/// Where the changes of a block are: the session, and their index in its transcript.
type Place = (SessionId, usize);

impl<'a> Searches<'a> {
    fn new(workspace: &'a Workspace, task: TaskId) -> Self {
        Self {
            workspace,
            task,
            silent: HashMap::new(),
        }
    }

    /// Searches `sessions`, the oldest first, for the block that wrote `line`, from the newest
    /// block of the newest session back.
    fn search(mut self, line: &CommittedLine, sessions: &[&Session]) -> Searched {
        let mut search = Search::new(line);
        let mut transcripts = HashMap::new();
        let mut not_found = Vec::new();
        for session in sessions.iter().rev() {
            let transcript = match self.transcript(session) {
                Ok(transcript) => transcript,
                Err(why) => {
                    not_found.push((*session, why));
                    continue;
                }
            };
            let (next, why) = self.search_session(&mut search, session, &transcript);
            not_found.push((*session, why));
            transcripts.insert(session.id(), transcript);
            if next == Next::Stop {
                break;
            }
        }
        let (found, likely) = match search.finish() {
            Outcome::Wrote(place) => (Some(place), false),
            Outcome::WroteLikely(place) => (Some(place), true),
            Outcome::Undecided => {
                for (_, why) in &mut not_found {
                    if *why == WhyNotFound::NotWritten {
                        *why = WhyNotFound::Undecided;
                    }
                }
                (None, false)
            }
            Outcome::NoBlock => (None, false),
        };
        let passage = found.and_then(|(session, block)| {
            let transcript = transcripts.get(&session)?;
            let changed = transcript
                .changes()
                .find(|changed| changed.block == block)?;
            Some(passage_view(session, likely, transcript.passage(changed)))
        });
        if let Some((written_in, _)) = found {
            // Where the line is known to be from, a session that did not write it says nothing.
            not_found.retain(|(session, why)| {
                session.id() != written_in && *why != WhyNotFound::NotWritten
            });
        }
        let state = self.workspace.state();
        Searched {
            passage,
            not_found_in: not_found
                .into_iter()
                .map(|(session, why)| NotFoundView {
                    session: session.id(),
                    label: state.actor_label(&session.actor()),
                    device: state.device_name(session.device()),
                    why,
                })
                .collect(),
        }
    }

    /// Goes through the blocks of `session`, the newest first. Also says why the line is not
    /// found there, for when it is not.
    fn search_session(
        &mut self,
        search: &mut Search<Place>,
        session: &Session,
        transcript: &ReadTranscript,
    ) -> (Next, WhyNotFound) {
        if !transcript.has_snapshots() {
            return (Next::Older, WhyNotFound::NoSnapshots);
        }
        let mut unreadable = None;
        for changed in transcript.changes().rev() {
            if !search.concerns(changed.files) {
                continue;
            }
            let files = match self.changes(session, changed.against, changed.snapshot) {
                Ok(files) => files,
                Err(reason) => {
                    unreadable.get_or_insert(reason);
                    continue;
                }
            };
            let place = (session.id(), changed.block);
            if search.take(&files, place) == Next::Stop {
                return (Next::Stop, WhyNotFound::NotWritten);
            }
        }
        let why = match unreadable {
            Some(reason) => WhyNotFound::Unreadable { reason },
            None if transcript.left_out(search.path()) => WhyNotFound::LeftOut,
            None => WhyNotFound::NotWritten,
        };
        (Next::Older, why)
    }

    fn is_here(&self, session: &Session) -> bool {
        session.device() == self.workspace.device_key()
    }

    /// The transcript of `session`: this device's own, or as much as its device sends.
    fn transcript(&mut self, session: &Session) -> Result<ReadTranscript, WhyNotFound> {
        let path = transcript_path(self.workspace, session.id());
        if !self.is_here(session) {
            if let Some(reason) = self.silent.get(&session.device()) {
                return Err(WhyNotFound::NoAnswer {
                    reason: reason.clone(),
                });
            }
            if let Err(why) = fetch_transcript(self.workspace, session.id(), &path) {
                if let WhyNotFound::NoAnswer { reason } = &why {
                    self.silent.insert(session.device(), reason.clone());
                }
                return Err(why);
            }
        }
        if !path.is_file() {
            return Err(WhyNotFound::NoTranscript);
        }
        ReadTranscript::open(&path).map_err(|error| WhyNotFound::Unreadable {
            reason: format!("{error:#}"),
        })
    }

    /// What the snapshot `snapshot` of `session` changed against `against`: read here when the
    /// session ran here, which needs no daemon, and otherwise asked of its device.
    fn changes(
        &self,
        session: &Session,
        against: GitOid,
        snapshot: GitOid,
    ) -> Result<Vec<FileDiff>, String> {
        if self.is_here(session) {
            let workspace = self.workspace;
            let workforce_directory = workspace.data.workforce(&workspace.workforce());
            return wf_vcs::snapshot_changes(&workforce_directory, self.task, against, snapshot)
                .map(|diff| wf_vcs::diff::parse(&diff))
                .map_err(|error| wf_core::error_chain(&error));
        }
        let asked = self
            .workspace
            .snapshot_changes(self.task, session.id(), against, snapshot)
            .map_err(|error| format!("{error:#}"))?;
        match asked {
            Some(ChangesDiff::Answer(ChangesAnswer::Changes(diff))) => {
                Ok(wf_vcs::diff::parse(&diff))
            }
            Some(ChangesDiff::Answer(ChangesAnswer::NotHere)) => {
                Err("its device does not have the snapshot".to_owned())
            }
            Some(ChangesDiff::Answer(ChangesAnswer::TooLarge)) => {
                Err("what a block changed is too large to send".to_owned())
            }
            Some(ChangesDiff::NoAnswer { reason, .. }) => {
                Err(format!("its device did not answer: {reason}"))
            }
            None => Err("no daemon runs here to ask its device".to_owned()),
        }
    }
}

/// Has the daemon bring its copy at `path` of the transcript of `session`, of another device, up
/// to date.
fn fetch_transcript(
    workspace: &Workspace,
    session: SessionId,
    path: &Path,
) -> Result<(), WhyNotFound> {
    let no_answer = |reason: String| WhyNotFound::NoAnswer { reason };
    let size = || std::fs::metadata(path).map_or(0, |metadata| metadata.len());
    let (mut had, mut since) = (size(), Instant::now());
    loop {
        let copy = workspace
            .follow_transcript(session)
            .map_err(|error| no_answer(format!("{error:#}")))?
            .ok_or(WhyNotFound::NoDaemon)?;
        match copy {
            TranscriptCopy::CaughtUp | TranscriptCopy::Complete => return Ok(()),
            TranscriptCopy::NoAnswer { reason, .. } => return Err(no_answer(reason)),
            TranscriptCopy::NotHere { .. } => return Err(WhyNotFound::NoTranscript),
            TranscriptCopy::Fetching => {}
        }
        let has = size();
        if has > had {
            (had, since) = (has, Instant::now());
        } else if since.elapsed() > COPY_TIMEOUT {
            return Err(no_answer("it sent nothing in time".to_owned()));
        }
        std::thread::sleep(COPY_INTERVAL);
    }
}

fn passage_view(session: SessionId, likely: bool, passage: Passage) -> PassageView {
    let snapshot = passage.snapshot.to_string();
    let said = |said: Vec<Said>| {
        said.into_iter()
            .map(|said| SaidView {
                kind: match said.kind {
                    Thinking::Message => SaidKind::Message,
                    Thinking::Thought => SaidKind::Thought,
                },
                text: said.text,
            })
            .collect()
    };
    PassageView {
        session,
        at: passage.at,
        likely,
        before: said(passage.before),
        calls: passage.calls,
        files: passage.files,
        after: said(passage.after),
        open: format!(
            "wf session watch {} --at {}",
            session.short(),
            wf_core::session::short_commit(&snapshot)
        ),
        snapshot,
    }
}
