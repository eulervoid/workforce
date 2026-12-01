use std::fmt::Write;

use super::activity::activity;
use super::item::{body, bundle_state_icon, bundle_state_label, item_list};
use super::table::table;
use super::text::*;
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
            bundle.title.clone(),
            progress_label(&bundle.progress),
        ]);
    }
    format!("{table}\n")
}

pub fn bundle_detail(detail: &BundleDetail) -> String {
    bundle_detail_for(detail, text_width(), text_format())
}

/// [`bundle_detail`] with prose wrapped to `width`, or not at all, and its markdown in `format`.
pub fn bundle_detail_for(detail: &BundleDetail, width: Option<usize>, format: Format) -> String {
    let summary = &detail.summary;
    let mut out = String::new();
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
        out.push('\n');
        out.push_str(&body(&detail.body, width, format));
    }
    out.push('\n');
    out.push_str(&item_list(&detail.tasks));
    if !detail.activity.is_empty() {
        out.push_str(&activity(&detail.activity, width, format));
    }
    out
}
