//! `wf diff`, `wf checkout` and `wf path`: the work of an item in git.

use anyhow::{Context, anyhow, bail};
use serde::Serialize;
use wf_core::id::{CommentId, HashId, SessionId, TaskId};
use wf_core::identity::DeviceKey;
use wf_core::remedy::Remedy;
use wf_core::review::ReviewStatus;
use wf_core::session::{CommitId, GitOid, Session, SessionRole};
use wf_daemon::proto::{ChangesDiff, LiveDiff, SnapshotDiff};
use wf_net::{ChangesAnswer, DiffAnswer, Uncommitted, WorkAt};

use super::emit;
use super::task::{Scope, choose_task};
use crate::interactive::Mode;
use crate::report::advised;
use crate::workspace::Workspace;

#[derive(Serialize)]
struct DiffView {
    item: String,
    /// The device the diff was read from, when the session of the item runs on another one.
    device: Option<String>,
    commit: String,
    /// The merge that brought the work into the target, whose diff it is once there is one.
    merge: Option<String>,
    /// What the commits of the work change; `None` while the branch has no commits ahead of the
    /// target, empty when its commits change nothing.
    committed: Option<String>,
    /// What the files of the agent repository change against `commit`, as the latest snapshot of
    /// the live work session shows them; absent without one, empty when they change nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    uncommitted: Option<String>,
}

const NO_COMMITS: &str = "the agent has not made any commits";

/// The text of the two parts of a diff: what the commits change, or that there are none, then
/// what is uncommitted under a header of its own, when a snapshot was read.
fn diff_text(committed: Option<&str>, uncommitted: Option<&str>, head: &str) -> String {
    let mut text = match committed {
        Some(diff) => diff.to_owned(),
        None => format!("{NO_COMMITS}\n"),
    };
    if let Some(diff) = uncommitted {
        text.push_str(&uncommitted_text(diff, head));
    }
    text
}

/// The uncommitted part of a diff under its header, `head` the commit it is against.
fn uncommitted_text(diff: &str, head: &str) -> String {
    let diff = if diff.is_empty() {
        "no changes\n"
    } else {
        diff
    };
    format!(
        "\nuncommitted, against {}\n{diff}",
        wf_core::session::short_commit(head)
    )
}

/// The work on an item: once merged, the merge that brought it into the target, also while the log
/// does not record it yet; before, the head of its branch, or after the branch is gone, what was
/// submitted.
pub(crate) fn task_work(
    workspace: &Workspace,
    git: &wf_vcs::GitCli,
    id: TaskId,
) -> anyhow::Result<wf_vcs::Work> {
    let submission = workspace.state().submission(id);
    if let (Some(ReviewStatus::Merged { commit: merge }), Some((Some(commit), _))) =
        (workspace.state().review_status(id), submission)
    {
        let task = workspace.state().task_including_archived(id);
        let onto = task
            .into_iter()
            .flat_map(|task| task.merges())
            .find(|recorded| recorded.commit == merge)
            .and_then(|recorded| recorded.onto);
        return Ok(wf_vcs::Work::Merged {
            merge,
            onto,
            commit,
        });
    }
    let target = target(workspace, id)?;
    let branch_work = git.branch_work(id, &target)?;
    // A merge moves the target before it is recorded. Work that went on since is still unmerged.
    if let Some((Some(submitted), _)) = submission
        && branch_work
            .as_ref()
            .is_none_or(|work| work.commit() == submitted)
        && let Some(landed) = git.landed_work(submitted, &target)?
    {
        return Ok(landed);
    }
    if let Some(work) = branch_work {
        return Ok(work);
    }
    match submission {
        Some((Some(commit), _)) if git.find_commit(&commit.to_string())?.is_none() => {
            Err(work_not_here(workspace, id))
        }
        Some((Some(commit), _)) => Ok(wf_vcs::Work::Unmerged { target, commit }),
        Some((None, _)) => bail!(
            "#{} was submitted without commits, there is no work to show",
            id.short()
        ),
        None => Err(work_not_here(workspace, id)),
    }
}

/// Why this machine has no commits of `id`: they are on another one, or there are none.
fn work_not_here(workspace: &Workspace, id: TaskId) -> anyhow::Error {
    let state = workspace.state();
    let item = id.short();
    let elsewhere = |session: &&Session| session.device() != workspace.device_key();
    if let Some(session) = state.holder(id, &SessionRole::Work).filter(elsewhere) {
        let device = state.device_name(session.device());
        let remedy = if workspace.follows_daemon() {
            Remedy::run("see what it has so far", format!("wf task diff {item}"))
        } else {
            Remedy::run(
                "start the daemon, which asks that machine for it",
                "wf daemon start",
            )
        };
        return advised(
            format!("the work on #{item} is still only on {device}, where its session runs"),
            remedy,
        );
    }
    let named = state
        .sessions()
        .filter(|session| session.task() == id && session.head().is_some())
        .max_by_key(|session| session.started())
        .filter(elsewhere);
    match named {
        Some(session) => {
            let device = state.device_name(session.device());
            advised(
                format!("the work on #{item} is still only on {device}"),
                Remedy::new(format!(
                    "it arrives once the daemons of this machine and of {device} reach each other"
                )),
            )
        }
        None => anyhow!("#{item} has no work yet"),
    }
}

/// The latest snapshot of the live work session of `id` when it runs on this device: the tree of
/// the uncommitted part of its work. `None` without one.
pub(crate) fn snapshot_here(workspace: &Workspace, id: TaskId) -> anyhow::Result<Option<GitOid>> {
    let Some(session) = workspace
        .state()
        .holder(id, &SessionRole::Work)
        .filter(|session| session.device() == workspace.device_key())
    else {
        return Ok(None);
    };
    let workforce_directory = workspace.data.workforce(&workspace.workforce());
    Ok(wf_vcs::latest_snapshot(
        &workforce_directory,
        id,
        session.id(),
    )?)
}

/// The uncommitted part of the work on `id` at `snapshot`, a snapshot of this device, against
/// `head`.
pub(crate) fn uncommitted_here(
    workspace: &Workspace,
    id: TaskId,
    head: CommitId,
    snapshot: GitOid,
) -> anyhow::Result<Uncommitted> {
    let workforce_directory = workspace.data.workforce(&workspace.workforce());
    Ok(Uncommitted {
        snapshot,
        diff: wf_vcs::snapshot_diff(&workforce_directory, id, head, snapshot)?,
    })
}

/// What the work on an item changes, and where it was read.
pub(crate) enum TaskDiff {
    /// Read from the branch in this repository.
    Local(wf_vcs::Work),
    /// Read from the device of the live session of the item.
    Device { device: DeviceKey, diff: DeviceDiff },
}

/// What the device of the session of an item came to when it was asked.
pub(crate) enum DeviceDiff {
    Work(wf_net::Work),
    /// The work is still where the caller last had it.
    Unchanged,
    /// The device could not be asked.
    NoAnswer(String),
}

/// The changes of `id`: those of its live session when it runs on another device, asked of that
/// device with `since`, where the work was in the answer the caller last had; otherwise
/// [`task_work`].
pub(crate) fn task_diff(
    workspace: &Workspace,
    git: &wf_vcs::GitCli,
    id: TaskId,
    since: Option<WorkAt>,
) -> anyhow::Result<TaskDiff> {
    let session_device = workspace
        .state()
        .holder(id, &SessionRole::Work)
        .map(|session| session.device())
        .filter(|device| *device != workspace.device_key());
    let merged = matches!(
        workspace.state().review_status(id),
        Some(ReviewStatus::Merged { .. })
    );
    if let (Some(device), false) = (session_device, merged)
        && let Some(live) = workspace.live_diff(id, since)?
        && let Some(diff) = device_answer(id, device, live)?
    {
        return Ok(diff);
    }
    Ok(TaskDiff::Local(task_work(workspace, git, id)?))
}

/// What the daemon's answer for the session of `id` on `device` shows; `None` when the session
/// is over, so the work is read here.
fn device_answer(
    id: TaskId,
    device: DeviceKey,
    live: LiveDiff,
) -> anyhow::Result<Option<TaskDiff>> {
    let shown = |device, diff| Ok(Some(TaskDiff::Device { device, diff }));
    match live {
        LiveDiff::Answer(DiffAnswer::Work(work)) => shown(device, DeviceDiff::Work(work)),
        LiveDiff::Answer(DiffAnswer::Unchanged) => shown(device, DeviceDiff::Unchanged),
        LiveDiff::NoAnswer { device, reason } => shown(device, DeviceDiff::NoAnswer(reason)),
        LiveDiff::Answer(DiffAnswer::NotHere) => bail!(
            "the device of the session of #{}, {}, has no branch or agent repository of it",
            id.short(),
            device.fmt_short()
        ),
        LiveDiff::Answer(DiffAnswer::TooLarge) => bail!(
            "the work of #{} on {} is too large to show from there",
            id.short(),
            device.fmt_short()
        ),
        LiveDiff::NoSession => Ok(None),
    }
}

/// The work on `id` at the snapshot `comment` shows (SPEC §10), from the device of the session
/// that took it: against the target, committed and uncommitted apart. `None` when the comment
/// shows none.
pub(crate) fn comment_work(
    workspace: &Workspace,
    id: TaskId,
    comment: CommentId,
) -> anyhow::Result<Option<wf_net::Work>> {
    let Some(at) = workspace.state().comment_snapshot(id, comment) else {
        return Ok(None);
    };
    let Some(diff) = workspace.snapshot_diff(id, at)? else {
        bail!("the work at a comment is read through the daemon, which is not running");
    };
    let label = |device| crate::view::device_label(workspace.state(), device);
    match diff {
        SnapshotDiff::Answer(DiffAnswer::Work(work)) => Ok(Some(work)),
        SnapshotDiff::Answer(DiffAnswer::NotHere) => bail!(
            "the device of the session, {}, has no snapshot of the work at this comment",
            workspace
                .state()
                .session(at.session())
                .map(|session| label(session.device()))
                .unwrap_or_default()
        ),
        SnapshotDiff::Answer(DiffAnswer::TooLarge) => {
            bail!("the work at this comment is too large to show from its device")
        }
        SnapshotDiff::Answer(DiffAnswer::Unchanged) => {
            bail!("the device answered that nothing changed, which was not asked")
        }
        SnapshotDiff::NoAnswer { device, reason } => bail!(
            "the session ran on {}, which did not answer: {reason}",
            label(device)
        ),
    }
}

/// What the snapshot `snapshot` of `session` changed against `against`, the snapshot before it,
/// from the device of the session (SPEC §10).
pub(crate) fn snapshot_changes(
    workspace: &Workspace,
    session: SessionId,
    against: GitOid,
    snapshot: GitOid,
) -> anyhow::Result<Vec<wf_vcs::diff::FileDiff>> {
    let Some(item) = workspace
        .state()
        .session(session)
        .map(|session| session.task())
    else {
        bail!("session {} is not known here", session.short());
    };
    let Some(diff) = workspace.snapshot_changes(item, session, against, snapshot)? else {
        bail!("what a block changed is read through the daemon, which is not running");
    };
    let label = |device| crate::view::device_label(workspace.state(), device);
    match diff {
        ChangesDiff::Answer(ChangesAnswer::Changes(diff)) => Ok(wf_vcs::diff::parse(&diff)),
        ChangesDiff::Answer(ChangesAnswer::NotHere) => bail!(
            "the device of the session, {}, has no such snapshot",
            workspace
                .state()
                .session(session)
                .map(|session| label(session.device()))
                .unwrap_or_default()
        ),
        ChangesDiff::Answer(ChangesAnswer::TooLarge) => {
            bail!("the diff is too large to show from its device")
        }
        ChangesDiff::NoAnswer { device, reason } => bail!(
            "the session ran on {}, which did not answer: {reason}",
            label(device)
        ),
    }
}

/// The target of `id`, which its work is compared against.
fn target(workspace: &Workspace, id: TaskId) -> anyhow::Result<String> {
    let target = workspace.state().target_of_id(id);
    Ok(target
        .with_context(|| format!("there is no item #{}", id.short()))?
        .to_string())
}

pub(super) fn diff(
    json: bool,
    mode: Mode,
    workspace: &Workspace,
    id: TaskId,
    git_args: &[String],
) -> anyhow::Result<()> {
    let git = workspace.repository()?;
    let work = match task_diff(workspace, &git, id, None)? {
        TaskDiff::Local(work) => work,
        TaskDiff::Device { device, diff } => {
            return device_diff(json, workspace, id, device, diff);
        }
    };
    let has_commits = git.has_commits(&work)?;
    let snapshot = match (&work, snapshot_here(workspace, id)?) {
        (wf_vcs::Work::Unmerged { commit, .. }, Some(snapshot)) => Some((*commit, snapshot)),
        (wf_vcs::Work::Unmerged { .. } | wf_vcs::Work::Merged { .. }, _) => None,
    };
    let workforce_directory = workspace.data.workforce(&workspace.workforce());
    match mode {
        // Both parts through git, with the same arguments and pager, one after the other.
        Mode::Interactive if has_commits => {
            git.show_diff(&work, git_args, wf_vcs::Pager::AsConfigured)?;
            if let Some((head, snapshot)) = snapshot {
                println!("\nuncommitted, against {}", head.short());
                wf_vcs::show_snapshot_diff(
                    &workforce_directory,
                    id,
                    head,
                    snapshot,
                    git_args,
                    wf_vcs::Pager::AsConfigured,
                )?;
            }
            Ok(())
        }
        Mode::Interactive | Mode::Scripted => {
            let view = DiffView {
                item: id.to_base32(),
                device: None,
                commit: work.commit().to_string(),
                merge: match &work {
                    wf_vcs::Work::Unmerged { .. } => None,
                    wf_vcs::Work::Merged { merge, .. } => Some(merge.to_string()),
                },
                committed: if has_commits {
                    Some(git.diff(&work, git_args)?)
                } else {
                    None
                },
                uncommitted: match snapshot {
                    Some((head, snapshot)) => Some(wf_vcs::snapshot_diff_with(
                        &workforce_directory,
                        id,
                        head,
                        snapshot,
                        git_args,
                    )?),
                    None => None,
                },
            };
            emit(json, &view, |view| {
                diff_text(
                    view.committed.as_deref(),
                    view.uncommitted.as_deref(),
                    &view.commit,
                )
            })
        }
    }
}

/// `wf task diff --at <comment>`: the work at the snapshot the comment shows, as its session's
/// device has it. Git's own options and pager do not apply to a diff read there.
pub(super) fn diff_at(
    json: bool,
    workspace: &Workspace,
    id: TaskId,
    comment: &str,
) -> anyhow::Result<()> {
    let comments: Vec<CommentId> = match workspace.state().task(id) {
        Some(wf_core::item::TaskEntry::Live(item)) => {
            item.item().comments().keys().copied().collect()
        }
        Some(wf_core::item::TaskEntry::Archived(_)) | None => Vec::new(),
    };
    let comment = wf_core::id::resolve_prefix(comment, comments)?;
    let Some(work) = comment_work(workspace, id, comment)? else {
        bail!(
            "comment {} of #{} shows no work: only a comment by a work session, or one that \
             resolves a blocker a work session parked on, has a snapshot of it",
            comment.short(),
            id.short()
        );
    };
    let view = DiffView {
        item: id.to_base32(),
        device: None,
        commit: work.head.to_string(),
        merge: None,
        committed: Some(work.committed.clone()),
        uncommitted: work.uncommitted.map(|uncommitted| uncommitted.diff),
    };
    emit(json, &view, |view| {
        let committed = view.committed.as_deref().unwrap_or_default();
        format!(
            "the work at comment {}, committed against {}\n{}",
            comment.short(),
            work.target,
            diff_text(Some(committed), view.uncommitted.as_deref(), &view.commit)
        )
    })
}

/// Prints the diff read from the device of the session, saying which device it came from. Git's
/// own options and pager do not apply to a diff that was read elsewhere.
fn device_diff(
    json: bool,
    workspace: &Workspace,
    id: TaskId,
    device: DeviceKey,
    diff: DeviceDiff,
) -> anyhow::Result<()> {
    let label = crate::view::device_label(workspace.state(), device);
    let (view, text) = device_view(id, device, &label, diff)?;
    emit(json, &view, |_| text)
}

/// What `wf task diff` shows of the diff read from `device`, called `label`: the data for
/// `--json` and the text.
fn device_view(
    id: TaskId,
    device: DeviceKey,
    label: &str,
    diff: DeviceDiff,
) -> anyhow::Result<(DiffView, String)> {
    match diff {
        DeviceDiff::Work(work) => {
            let head = work.head.to_string();
            let uncommitted = work.uncommitted.map(|uncommitted| uncommitted.diff);
            let text = format!(
                "committed on {label}, against {}\n{}",
                work.target,
                diff_text(Some(&work.committed), uncommitted.as_deref(), &head)
            );
            let view = DiffView {
                item: id.to_base32(),
                device: Some(device.to_string()),
                commit: head,
                merge: None,
                committed: Some(work.committed),
                uncommitted,
            };
            Ok((view, text))
        }
        DeviceDiff::NoAnswer(reason) => {
            bail!(
                "the session of #{} runs on {label}, which did not answer: {reason}",
                id.short()
            )
        }
        DeviceDiff::Unchanged => {
            bail!("{label} answered that nothing changed, which was not asked")
        }
    }
}

#[derive(Serialize)]
struct CheckoutView {
    /// The item checked out, or `None` after going back.
    item: Option<String>,
    commit: Option<String>,
}

pub(super) fn checkout(
    json: bool,
    mode: Mode,
    workspace: &Workspace,
    item: Option<String>,
) -> anyhow::Result<()> {
    let checkout = workspace.checkout()?;
    if item.as_deref() == Some("-") {
        checkout.checkout_previous()?;
        let view = CheckoutView {
            item: None,
            commit: None,
        };
        return emit(json, &view, |_| {
            "back where the checkout was before\n".to_string()
        });
    }
    let id = choose_task(workspace, mode, item, Scope::Live)?;
    let commit = task_work(workspace, &workspace.repository()?, id)?.commit();
    checkout.checkout_detached(commit)?;
    let view = CheckoutView {
        item: Some(id.to_base32()),
        commit: Some(commit.to_string()),
    };
    emit(json, &view, |view| {
        format!(
            "checked out the work of #{} at {}, detached; `wf task checkout -` goes back\n",
            id.short(),
            wf_core::session::short_commit(view.commit.as_deref().unwrap_or_default())
        )
    })
}

#[derive(Serialize)]
struct PathView {
    item: String,
    path: String,
}

pub(super) fn path(
    json: bool,
    mode: Mode,
    workspace: &Workspace,
    item: Option<String>,
) -> anyhow::Result<()> {
    let id = choose_task(workspace, mode, item, Scope::Live)?;
    let path = wf_vcs::task_repository(&workspace.data.workforce(&workspace.workforce()), id);
    if !path.is_dir() {
        let merged = match workspace.state().review_status(id) {
            Some(ReviewStatus::Merged { commit }) => {
                format!("; its work was merged as {}", commit.short())
            }
            Some(
                ReviewStatus::NotNeeded { .. }
                | ReviewStatus::Awaiting { .. }
                | ReviewStatus::ChangesRequested
                | ReviewStatus::RoundLimitReached { .. }
                | ReviewStatus::Approved { .. },
            )
            | None => String::new(),
        };
        bail!("#{} has no repository on this machine{merged}", id.short());
    }
    let view = PathView {
        item: id.to_base32(),
        path: path.display().to_string(),
    };
    emit(json, &view, |view| format!("{}\n", view.path))
}

#[cfg(test)]
mod tests {
    use wf_core::identity::DeviceSigner;
    use wf_daemon::proto::LiveDiff;
    use wf_net::{DiffAnswer, Work};

    use super::*;

    fn device() -> DeviceKey {
        DeviceSigner::generate([1; 32]).key()
    }

    fn commit() -> CommitId {
        CommitId::Git("a8d4948400000000000000000000000000000000".parse().unwrap())
    }

    #[test]
    fn the_diff_of_a_device_is_shown_with_the_device_and_its_commit() {
        let id = TaskId::from_bytes([2; 32]);
        let work = Work {
            target: "main".to_owned(),
            head: commit(),
            committed: "diff --git a/f b/f\n".to_owned(),
            uncommitted: None,
        };
        let (view, text) = device_view(id, device(), "laptop", DeviceDiff::Work(work)).unwrap();
        assert_eq!(view.device, Some(device().to_string()));
        assert_eq!(view.commit, commit().to_string());
        assert_eq!(view.merge, None);
        assert_eq!(view.committed.as_deref(), Some("diff --git a/f b/f\n"));
        assert_eq!(
            text,
            "committed on laptop, against main\ndiff --git a/f b/f\n"
        );
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(json["device"], device().to_string());
        assert_eq!(json["committed"], "diff --git a/f b/f\n");
    }

    #[test]
    fn the_uncommitted_part_of_a_device_follows_the_committed_one_under_its_header() {
        let id = TaskId::from_bytes([2; 32]);
        let work = Work {
            target: "main".to_owned(),
            head: commit(),
            committed: "diff --git a/f b/f\n".to_owned(),
            uncommitted: Some(Uncommitted {
                snapshot: GitOid::from_bytes([3; 20]),
                diff: "diff --git a/g b/g\n".to_owned(),
            }),
        };
        let (view, text) = device_view(id, device(), "laptop", DeviceDiff::Work(work)).unwrap();
        assert_eq!(view.uncommitted.as_deref(), Some("diff --git a/g b/g\n"));
        assert_eq!(
            text,
            "committed on laptop, against main\ndiff --git a/f b/f\n\nuncommitted, against \
             a8d49484\ndiff --git a/g b/g\n"
        );
    }

    #[test]
    fn a_device_that_does_not_answer_is_an_error_naming_it_not_a_missing_branch() {
        let id = TaskId::from_bytes([2; 32]);
        let error = device_view(
            id,
            device(),
            "laptop",
            DeviceDiff::NoAnswer("timed out".to_owned()),
        )
        .map(|_| ())
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("runs on laptop, which did not answer: timed out"),
            "{error}"
        );
        assert!(!error.contains("missing"), "{error}");
    }

    #[test]
    fn a_device_without_the_branch_or_without_a_session_is_not_one_that_does_not_answer() {
        let id = TaskId::from_bytes([2; 32]);
        let error = device_answer(id, device(), LiveDiff::Answer(DiffAnswer::NotHere)).err();
        assert!(
            error
                .unwrap()
                .to_string()
                .contains("has no branch or agent repository")
        );
        assert!(
            device_answer(id, device(), LiveDiff::NoSession)
                .unwrap()
                .is_none()
        );
    }
}
