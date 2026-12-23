use std::fmt::Write;

use wf_core::id::HashId;
use wf_core::session::short_commit;

use super::text::*;
use crate::theme;
use crate::transcript::Format;
use crate::view::*;

/// Why a line is there: its commit and task, the reports, then the passage of the transcript.
pub fn blame(view: &BlameView) -> String {
    blame_for(view, text_width(), text_format())
}

/// [`blame`] wrapped to `width`, or not at all, its markdown in `format`.
pub fn blame_for(view: &BlameView, width: Option<usize>, format: Format) -> String {
    let dimmed = |text: String| paint(theme::text_dimmed(), text);
    let title = |text: &str| paint(theme::text_bold(), text);
    let mut out = format!(
        "{}  {}\n",
        dimmed(format!("{}:{}", view.file, view.line)),
        view.text.trim()
    );
    if let Some(commit) = &view.commit {
        out.push_str(&commit_line(&commit.commit, width, "  "));
    }
    out.push_str(&task_line(view.task.as_ref(), width));
    let _ = writeln!(out, "{}", fill(&origin(&view.origin), width, "  "));
    out.push_str(&reports(&view.sessions, width, format));

    if let Some(passage) = &view.passage {
        let when = passage
            .at
            .map(|at| dimmed(format!(" · {}", local_time(at, "%Y-%m-%d %H:%M"))))
            .unwrap_or_default();
        let _ = writeln!(out, "\n{}{when}", title("written in this passage"));
        if passage.likely {
            let text =
                "the file has more than one line like it; the lines around it say it was here";
            let _ = writeln!(out, "{}", fill(&format!("  {text}"), width, "  "));
        }
        out.push_str(&said(&passage.before, width, format));
        for call in &passage.calls {
            let _ = writeln!(out, "  {}", dimmed(call.clone()));
        }
        for file in &passage.files {
            let _ = writeln!(
                out,
                "  changed {}  {} {}",
                file.path,
                paint(theme::diff_added(), format!("+{}", file.added)),
                paint(theme::diff_removed(), format!("−{}", file.removed))
            );
        }
        out.push('\n');
        out.push_str(&said(&passage.after, width, format));
        let _ = writeln!(out, "  open it there: `{}`", passage.open);
    }

    if !view.not_found_in.is_empty() {
        let heading = match &view.passage {
            Some(_) => "it may have been written again since, in a transcript not searched",
            None => "the passage of the transcript that wrote it was not found",
        };
        let _ = writeln!(out, "\n{}", title(heading));
        for session in &view.not_found_in {
            let text = format!("  {}: {}", session.label, why(session));
            let _ = writeln!(out, "{}", fill(&text, width, TEXT));
        }
    }
    out
}

/// Where a commit came from: its task, then the reports.
pub fn commit_origin(view: &CommitOriginView) -> String {
    let width = text_width();
    let came_from = match &view.origin {
        OriginView::ChangedByMerge { .. } => "it is the merge of the task itself".to_owned(),
        origin_view @ (OriginView::Uncommitted
        | OriginView::InProgress
        | OriginView::Merged { .. }
        | OriginView::OutsideWf
        | OriginView::NotInTarget
        | OriginView::MaybeRebased { .. }) => origin(origin_view),
    };
    let mut out = commit_line(&view.commit, width, "");
    out.push_str(&task_line(view.task.as_ref(), width));
    let _ = writeln!(out, "{}", fill(&came_from, width, "  "));
    out.push_str(&reports(&view.sessions, width, text_format()));
    out
}

fn commit_line(commit: &BlamedCommitView, width: Option<usize>, indent: &str) -> String {
    let written = format!(
        "· {} · {}",
        commit.author,
        local_time(commit.at, "%Y-%m-%d %H:%M")
    );
    let text = format!(
        "{indent}commit {}  {}  {}",
        short_commit(&commit.id),
        commit.summary,
        paint(theme::text_dimmed(), written)
    );
    format!("{}\n", fill(&text, width, "  "))
}

fn task_line(task: Option<&BlamedTaskView>, width: Option<usize>) -> String {
    let Some(task) = task else {
        return String::new();
    };
    let archived = if task.archived { ", archived" } else { "" };
    let text = format!(
        "  task {} ({}{archived})  {}",
        id_label(task.id),
        task.state,
        paint(theme::text_bold(), &task.title)
    );
    format!("{}\n", fill(&text, width, "  "))
}

fn reports(sessions: &[BlamedSessionView], width: Option<usize>, format: Format) -> String {
    let mut out = String::new();
    for session in sessions {
        let _ = writeln!(
            out,
            "\n{} {}",
            paint(theme::text_bold(), "reports of"),
            paint(theme::agent(), &session.label)
        );
        if session.reports.is_empty() {
            let _ = writeln!(out, "  {}", paint(theme::text_dimmed(), "it wrote none"));
        }
        for report in &session.reports {
            let mut about = vec![local_time(report.at, "%Y-%m-%d %H:%M")];
            if report.kind == ReportKind::Note {
                about.push("the note it ended with".to_owned());
            }
            match &report.step {
                Some(StepRefView {
                    number: Some(number),
                    ..
                }) => about.push(format!("on step {number}")),
                Some(StepRefView { number: None, .. }) => {
                    about.push("on a step since edited".to_owned());
                }
                None => {}
            }
            about.push(report.comment.clone());
            let _ = writeln!(out, "  {}", paint(theme::text_dimmed(), about.join(" · ")));
            let _ = writeln!(
                out,
                "{}",
                markdown_text(&report.text, width, TEXT, format).as_str()
            );
        }
    }
    out
}

/// Where the text of a report or a passage starts.
const TEXT: &str = "    ";

/// What the agent said, a blank line after each paragraph.
fn said(paragraphs: &[SaidView], width: Option<usize>, format: Format) -> String {
    let mut out = String::new();
    for said in paragraphs {
        if said.kind == SaidKind::Thought {
            let _ = writeln!(out, "  {}", paint(theme::text_dimmed(), "thinking"));
        }
        let _ = writeln!(
            out,
            "{}\n",
            markdown_text(&said.text, width, TEXT, format).as_str()
        );
    }
    out
}

fn origin(origin: &OriginView) -> String {
    match origin {
        OriginView::Uncommitted => "not committed yet, so nothing is known of it".to_owned(),
        OriginView::InProgress => "on the branch of the task, not merged yet".to_owned(),
        OriginView::Merged { merge } => format!("merged as {}", short_commit(merge)),
        OriginView::ChangedByMerge { merge } => format!(
            "the merge {} itself changed the line, so no session wrote it",
            short_commit(merge)
        ),
        OriginView::OutsideWf => {
            "made outside wf: no merge of a task brought the commit in".to_owned()
        }
        OriginView::NotInTarget => {
            "no target and no branch of a task has the commit on this device".to_owned()
        }
        OriginView::MaybeRebased { task, merge } => format!(
            "came in before {}, the merge of #{}, and may be a commit of it rebased; the work that \
             was reviewed is not on this device to compare it with",
            short_commit(merge),
            task.short()
        ),
    }
}

fn why(session: &NotFoundView) -> String {
    let device = &session.device;
    match &session.why {
        WhyNotFound::NotWritten => "none of its snapshots brought the line in".to_owned(),
        WhyNotFound::Undecided => {
            "several of its blocks wrote a line like it, and the lines around it do not tell which"
                .to_owned()
        }
        WhyNotFound::NoSnapshots => {
            "it has no snapshots, as a session from before wf took them".to_owned()
        }
        WhyNotFound::LeftOut => "its snapshots left the file out, as it is too large".to_owned(),
        WhyNotFound::NoTranscript => format!("{device}, where it ran, has no transcript of it"),
        WhyNotFound::NoDaemon => format!(
            "it ran on {device}, which only the daemon can ask; start it with `wf daemon start`"
        ),
        WhyNotFound::NoAnswer { reason } => {
            format!("it ran on {device}, which did not answer: {reason}")
        }
        WhyNotFound::Unreadable { reason } => {
            format!("not all of it could be searched: {reason}")
        }
    }
}
