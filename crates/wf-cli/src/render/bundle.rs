use std::fmt::Write;

use super::activity::activity;
use super::item::{body, bundle_state_icon, bundle_state_label, bundle_tasks, into_target};
use super::table::table;
use super::text::*;
use crate::rendered::RenderedText;
use crate::theme;
use crate::transcript::Format;
use crate::view::*;
use wf_core::id::HashId;

/// `3/5 done · 4/9 steps`: how many tasks are finished, of how many, and the steps of the live ones.
fn progress_label(progress: &ProgressView) -> String {
    let mut parts = vec![format!(
        "{}/{} finished",
        progress.finished(),
        progress.total()
    )];
    if let Some(steps) = progress.steps {
        parts.push(format!("{}/{} steps", steps.done, steps.total));
    }
    parts.join(" · ")
}

pub fn bundle_choice(bundle: &BundleSummary) -> String {
    let state = if bundle.archived {
        "archived"
    } else {
        bundle.state.name()
    };
    format!(
        "{} #{} ({state})  {}",
        bundle_state_icon(bundle.state),
        bundle.id.short(),
        bundle.title,
    )
}

pub fn bundle_list(bundles: &[BundleSummary]) -> String {
    if bundles.is_empty() {
        return "no bundles\n".to_string();
    }
    let mut table = table(&["BUNDLE (STATE)", "PRIORITY", "TITLE", "TASKS"]);
    for bundle in bundles {
        let suffix = if bundle.archived { " · archived" } else { "" };
        table.add_row([
            bundle_state_label(bundle.id, bundle.state, suffix),
            bundle.priority.map_or_else(String::new, |priority| {
                paint(theme::priority(priority), priority)
            }),
            format!("{}{}", bundle.title, into_target(bundle.target.as_ref())),
            progress_label(&bundle.progress),
        ]);
    }
    format!("{table}\n")
}

pub fn bundle_detail(detail: &BundleDetail) -> String {
    bundle_detail_for(detail, text_width(), text_format()).into_string()
}

/// [`bundle_detail`] with prose wrapped to `width`, or not at all, and its markdown in `format`.
pub fn bundle_detail_for(
    detail: &BundleDetail,
    width: Option<usize>,
    format: Format,
) -> RenderedText {
    let summary = &detail.summary;
    let mut out = RenderedText::default();
    let mut line = |text: String, indent: &str| {
        let _ = writeln!(out, "{}", fill(&text, width, indent));
    };
    let archived = if summary.archived {
        " · bundle · archived"
    } else {
        " · bundle"
    };
    let label = bundle_state_label(summary.id, summary.state, archived);
    let title_indent = " ".repeat(textwrap::core::display_width(&label) + 1);
    line(
        format!("{label} {}", paint(theme::text_bold(), &summary.title)),
        &title_indent,
    );
    let mut status = Vec::new();
    if let Some(priority) = summary.priority {
        status.push(paint(theme::priority(priority), priority));
    }
    status.push(paint(
        theme::text_dimmed(),
        progress_label(&summary.progress),
    ));
    if let Some(target) = &summary.target {
        status.push(paint(theme::text_dimmed(), format!("target={target}")));
    }
    line(format!("  {}", status.join(" ")), "  ");
    line(
        format!(
            "  {} {} {}",
            paint_actor(&detail.author),
            paint(
                theme::text_dimmed(),
                format!("· created {}", short_time(detail.created))
            ),
            paint(
                theme::text_dimmed(),
                format!("· updated {}", short_time(detail.updated))
            ),
        ),
        "  ",
    );
    for backlink in &detail.referenced_by {
        let what = match &backlink.comment {
            Some(comment) => format!("{} on this", paint(theme::text_dimmed(), comment)),
            None => "this".to_string(),
        };
        line(
            format!(
                "  ↳ {} \"{}\" references {what}",
                id_label(backlink.item),
                backlink.title
            ),
            LINK_INDENT,
        );
    }
    for flag in &detail.flags {
        line(
            format!("  {}", paint(theme::warning(), format!("! {flag}"))),
            "    ",
        );
    }
    if !detail.body.is_empty() {
        out.push_str("\n");
        out.push(body(&detail.body, width, format));
    }
    out.push_str("\n");
    out.push_str(&bundle_tasks(&detail.tasks, width));
    if !detail.activity.is_empty() {
        out.push(activity(&detail.activity, width, format));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::WideTables;
    use wf_core::item::{BundleState, Priority};
    use wf_core::shown::ShownState;

    fn done_task(prefix: &str, title: &str, blocking: &[&str]) -> ItemSummary {
        let id = |prefix: &str| format!("{prefix:a<52}").parse().unwrap();
        ItemSummary {
            id: id(prefix),
            title: title.to_string(),
            state: ShownState::Done,
            priority: Some(Priority::P2),
            readiness: None,
            waiting: None,
            blocked_by: Vec::new(),
            blocking: blocking
                .iter()
                .map(|blocked| ItemRefView {
                    id: id(blocked),
                    title: "Blocked".to_string(),
                    state: ShownState::Open,
                    priority: None,
                })
                .collect(),
            labels: Vec::new(),
            steps: Some(StepsView { done: 3, total: 3 }),
            bundle: None,
            target: None,
            archived: false,
        }
    }

    #[test]
    fn the_tasks_of_a_bundle_stay_within_the_width_under_the_indent_of_its_text() {
        let detail = BundleDetail {
            summary: BundleSummary {
                id: format!("{:a<52}", "5mz7rh").parse().unwrap(),
                title: "ACP v2 loose ends".to_string(),
                state: BundleState::Open,
                priority: None,
                target: None,
                progress: ProgressView {
                    tasks: [(ShownState::Done, 2)].into(),
                    steps: None,
                },
                archived: false,
            },
            body: Vec::new(),
            author: ActorView {
                kind: ActorKind::Principal,
                label: "@ada".to_string(),
            },
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            tasks: vec![
                done_task(
                    "deuwgx",
                    "wf-cli tests never run a stale fake agent",
                    &["umiodi", "akzigs"],
                ),
                done_task(
                    "umiodi",
                    "Usage count leaves out the turns a v2 agent takes up by itself",
                    &["akzigs"],
                ),
            ],
            referenced_by: Vec::new(),
            activity: Vec::new(),
            flags: Vec::new(),
        };
        let shown = bundle_detail_for(&detail, Some(76), Format::Styled(WideTables::Wrapped));
        let shown = anstream::adapter::strip_str(shown.as_str()).to_string();
        for line in shown.lines() {
            assert!(textwrap::core::display_width(line) <= 76, "{shown}");
        }
        let (_, tasks) = shown.split_once("\n\n").unwrap();
        let tasks: Vec<&str> = tasks.lines().map(str::trim_end).collect();
        // The inline snapshot leaves out the indent all lines share.
        assert!(tasks.iter().all(|line| line.starts_with("  ")), "{shown}");
        insta::assert_snapshot!(tasks.join("\n"), @"
        TASK (STATE)      PRIORITY  TITLE                       STEPS  BLOCKING
        ✓ #deuwgx (done)  P2        wf-cli tests never run a    3/3    #umiodi +1
                                    stale fake agent
        ✓ #umiodi (done)  P2        Usage count leaves out the  3/3    #akzigs
                                    turns a v2 agent takes up
                                    by itself
        ");
    }
}
