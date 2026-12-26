use std::fmt::Write;

use super::activity::*;
use super::stats::task_stats_lines;
use super::table::table;
use super::text::*;
use crate::cli::TaskGrouping;
use crate::markdown::{self, WideTables};
use crate::rendered::RenderedText;
use crate::theme;
use crate::transcript::Format;
use crate::view::*;
use wf_core::graph::Readiness;
use wf_core::id::HashId;
use wf_core::inbox::InboxKind;
use wf_core::item::BundleState;
use wf_core::policy::BranchName;
use wf_core::shown::ShownState;

pub(crate) fn state_icon(state: ShownState) -> &'static str {
    match state {
        ShownState::Draft => "◌",
        ShownState::Open => "○",
        ShownState::Active => "◐",
        ShownState::Review => "◎",
        ShownState::Merging => "◕",
        ShownState::Done => "✓",
        ShownState::Cancelled => "✗",
    }
}

fn readiness_icon(readiness: Readiness) -> &'static str {
    match readiness {
        Readiness::Ready => "○",
        Readiness::Claimed => "◐",
        Readiness::Blocked => "⊘",
        Readiness::Held(_) => "⏸",
        Readiness::Unstaffed => "∅",
        Readiness::Stranded => "⚠",
    }
}

/// The icon of an item: its state's icon, or one for what it waits on: `⧗` an open blocker, `△`
/// open change requests in review, `!` a merge that fails, `∅` requirements no agent
/// meets, `⚠` a cancelled dependency.
pub fn item_icon(
    state: ShownState,
    readiness: Option<Readiness>,
    waiting: Option<Waiting>,
) -> &'static str {
    match (waiting, readiness) {
        (Some(Waiting::Blocker), _) => "⧗",
        (Some(Waiting::ChangeRequests), _) => "△",
        (Some(Waiting::CannotMerge), _) => "!",
        (None, Some(readiness @ (Readiness::Unstaffed | Readiness::Stranded))) => {
            readiness_icon(readiness)
        }
        (
            None,
            Some(Readiness::Ready | Readiness::Claimed | Readiness::Blocked | Readiness::Held(_))
            | None,
        ) => state_icon(state),
    }
}

/// The style of [`item_icon`]: its state's, or that of what the item waits on.
pub fn item_icon_style(
    state: ShownState,
    readiness: Option<Readiness>,
    waiting: Option<Waiting>,
) -> anstyle::Style {
    match (waiting, readiness) {
        (Some(Waiting::Blocker), _) => theme::attention(),
        (Some(Waiting::ChangeRequests | Waiting::CannotMerge), _) => theme::warning(),
        (None, Some(readiness @ (Readiness::Unstaffed | Readiness::Stranded))) => {
            theme::readiness(readiness)
        }
        (
            None,
            Some(Readiness::Ready | Readiness::Claimed | Readiness::Blocked | Readiness::Held(_))
            | None,
        ) => theme::state(state),
    }
}

/// `○ #7ph6ds (open)  Title`. Pickers take plain text, so nothing is colored.
pub fn task_choice(summary: &TaskSummary) -> String {
    let state = if summary.archived {
        "archived"
    } else {
        summary.state.name()
    };
    format!(
        "{} #{} ({state})  {}",
        item_icon(summary.state, summary.readiness, summary.waiting),
        summary.id.short(),
        summary.title,
    )
}

/// `○ #q7x2 (open) `, the icon and state colored by the state. An item that waits on a
/// blocker, on change requests, on a merge that fails or on a cancelled dependency gets that icon
/// instead ([`item_icon`]). `suffix` follows the state.
pub(super) fn item_label(
    id: impl HashId,
    state: ShownState,
    readiness: Option<Readiness>,
    waiting: Option<Waiting>,
    suffix: &str,
) -> String {
    format!(
        "{} {} {}{}{}{}",
        paint(
            item_icon_style(state, readiness, waiting),
            item_icon(state, readiness, waiting)
        ),
        id_label(id),
        paint(theme::text_dimmed(), "("),
        paint(theme::state(state), state.name()),
        paint(theme::text_dimmed(), suffix),
        paint(theme::text_dimmed(), ")"),
    )
}

/// `✓ #k3f7a2 (done)`: a task or a bundle that an item links to.
fn link_label(link: &LinkView) -> String {
    match link.state {
        ItemStateView::Task(state) => item_label(link.id, state, None, None, ""),
        ItemStateView::Bundle(state) => bundle_state_label(link.id, state, " · bundle"),
    }
}

/// `○ #k3f7a2 (open)` for a bundle: the icon and color of the task state of the same name.
pub(super) fn bundle_state_label(id: impl HashId, state: BundleState, suffix: &str) -> String {
    let style = theme::bundle_state(state);
    format!(
        "{} {} {}{}{}{}",
        paint(style, bundle_state_icon(state)),
        id_label(id),
        paint(theme::text_dimmed(), "("),
        paint(style, state.name()),
        paint(theme::text_dimmed(), suffix),
        paint(theme::text_dimmed(), ")"),
    )
}

pub(crate) fn bundle_state_icon(state: BundleState) -> &'static str {
    match state {
        BundleState::Draft => state_icon(ShownState::Draft),
        BundleState::Open => state_icon(ShownState::Open),
        BundleState::Done => state_icon(ShownState::Done),
        BundleState::Cancelled => state_icon(ShownState::Cancelled),
    }
}

const ITEM_COLUMNS: [&str; 5] = ["TASK (STATE)", "PRIORITY", "TITLE", "STEPS", "BLOCKING"];

fn item_row(item: &TaskSummary) -> [String; 5] {
    let suffix = if item.archived {
        " · archived"
    } else if item.readiness == Some(Readiness::Unstaffed) {
        " · unstaffed"
    } else {
        ""
    };
    let priority = item.priority.map_or_else(
        || paint(theme::text_dimmed(), "-"),
        |priority| paint(theme::priority(priority), priority),
    );
    let blocking = match item.blocking.split_first() {
        None => String::new(),
        Some((first, [])) => id_label(first.id),
        Some((first, rest)) => format!(
            "{} {}",
            id_label(first.id),
            paint(theme::text_dimmed(), format!("+{}", rest.len()))
        ),
    };
    [
        item_label(item.id, item.state, item.readiness, item.waiting, suffix),
        priority,
        format!("{}{}", item.title, into_target(item.target.as_ref())),
        steps_label(item.steps),
        blocking,
    ]
}

/// ` → release` after the title of what goes into another target than the policy's.
pub(super) fn into_target(target: Option<&BranchName>) -> String {
    target.map_or_else(String::new, |target| {
        format!(" {}", paint(theme::text_dimmed(), format!("→ {target}")))
    })
}

/// `2/5`, or nothing for an item without steps.
pub(super) fn steps_label(steps: Option<StepsView>) -> String {
    steps.map_or_else(String::new, |steps| {
        format!("{}/{}", steps.done, steps.total)
    })
}

pub fn task_list(items: &[TaskSummary]) -> String {
    if items.is_empty() {
        return "no tasks\n".to_string();
    }
    let mut table = table(&ITEM_COLUMNS);
    for item in items {
        table.add_row(item_row(item));
    }
    format!("{table}\n")
}

/// The tasks of a bundle as [`task_list`] shows them, under the indent of the bundle's detail and
/// within `width`; without one, within the terminal's.
pub(super) fn bundle_tasks(tasks: &[TaskSummary], width: Option<usize>) -> String {
    if tasks.is_empty() {
        return "  no tasks\n".to_string();
    }
    let mut table = table(&ITEM_COLUMNS);
    if let Some(width) = width {
        table.set_width(u16::try_from(width).unwrap_or(u16::MAX));
    }
    for task in tasks {
        table.add_row(item_row(task));
    }
    if let Some(first) = table.column_mut(0) {
        first.set_padding((2, 1));
    }
    format!("{table}\n")
}

/// The list row of each found item, with a line under its title for each field a word is in:
/// `body: …` or the name of the comment's author, the words highlighted. A word in the title is
/// highlighted in the row itself.
pub fn search_hits(hits: &[SearchHitView]) -> String {
    if hits.is_empty() {
        return "no tasks found\n".to_string();
    }
    let mut table = table(&ITEM_COLUMNS);
    for hit in hits {
        let mut row = item_row(&hit.task);
        let mut title = hit.task.title.clone();
        let mut lines = Vec::new();
        for found in &hit.matches {
            let context = highlighted(&found.text, &found.highlights);
            match found.field {
                MatchFieldView::Title => title = context,
                MatchFieldView::Body => lines.push(format!(
                    "{} {context}",
                    paint(theme::text_dimmed(), "body:")
                )),
                MatchFieldView::Comment => {
                    let author = found.by.as_ref().map_or_else(String::new, paint_actor);
                    lines.push(format!("{author} {context}"));
                }
            }
        }
        title.push_str(&into_target(hit.task.target.as_ref()));
        for line in lines {
            title.push_str("\n  ");
            title.push_str(&line);
        }
        row[2] = title;
        table.add_row(row);
    }
    format!("{table}\n")
}

/// `text` with the byte ranges `highlights` in bold and underlined.
fn highlighted(text: &str, highlights: &[[usize; 2]]) -> String {
    let style = theme::text_bold().underline();
    let mut out = String::new();
    let mut end_of_previous = 0;
    for [start, end] in highlights {
        out.push_str(&text[end_of_previous..*start]);
        out.push_str(&paint(style, &text[*start..*end]));
        end_of_previous = *end;
    }
    out.push_str(&text[end_of_previous..]);
    out
}

/// `◐ active (3)`: the group's icon and name, with the number of items.
fn group_heading(grouping: TaskGrouping, group: &TaskGroup) -> String {
    let Some(first) = group.tasks.first() else {
        return group.group.clone();
    };
    let (icon, heading_style) = match grouping {
        TaskGrouping::State => (state_icon(first.state), theme::state(first.state)),
        TaskGrouping::Readiness => match first.readiness {
            Some(readiness) => (readiness_icon(readiness), theme::readiness(readiness)),
            None => ("·", theme::text_dimmed()),
        },
        TaskGrouping::Bundle => match &first.bundle {
            Some(bundle) => (
                bundle_state_icon(bundle.state),
                theme::bundle_state(bundle.state),
            ),
            None => ("·", theme::text_dimmed()),
        },
        TaskGrouping::Label | TaskGrouping::Priority => ("·", theme::text_dimmed()),
    };
    format!(
        "{} {}",
        paint(heading_style, format!("{icon} {}", group.group)),
        paint(theme::text_dimmed(), format!("({})", group.tasks.len()))
    )
}

/// One table, so columns line up across groups; each group starts with a heading row.
pub fn task_groups(grouping: TaskGrouping, groups: &[TaskGroup]) -> String {
    if groups.is_empty() {
        return "no tasks\n".to_string();
    }
    let mut table = table(&ITEM_COLUMNS);
    for (index, group) in groups.iter().enumerate() {
        if index > 0 {
            table.add_row([""; 5]);
        }
        table.add_row([
            group_heading(grouping, group),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
        for item in &group.tasks {
            table.add_row(item_row(item));
        }
    }
    format!("{table}\n")
}

pub fn task_detail(detail: &TaskDetail) -> String {
    task_detail_for(detail, text_width(), text_format()).into_string()
}

/// [`task_detail`] with prose wrapped to `width`, or not at all, and its markdown in `format`.
pub fn task_detail_for(detail: &TaskDetail, width: Option<usize>, format: Format) -> RenderedText {
    let summary = &detail.summary;
    let mut out = RenderedText::default();
    // A header line continues under its text: past the label for the title, past `↳ ` for a link.
    let mut line = |text: String, indent: &str| {
        let _ = writeln!(out, "{}", fill(&text, width, indent));
    };
    let archived = if summary.archived { " · archived" } else { "" };
    let label = item_label(
        summary.id,
        summary.state,
        summary.readiness,
        summary.waiting,
        archived,
    );
    let title_indent = " ".repeat(textwrap::core::display_width(&label) + 1);
    line(
        format!("{label} {}", paint(theme::text_bold(), &summary.title)),
        &title_indent,
    );

    if let Some(status) = status_line(detail) {
        line(format!("  {status}"), "  ");
    }
    if let Some(merging) = &detail.merging {
        line(format!("  merging: {}", merging_label(merging)), "  ");
    }
    line(format!("  {}", byline(detail)), "  ");
    if detail.stats.sessions > 0 {
        for stats in task_stats_lines(&detail.stats) {
            line(format!("  {}", paint(theme::text_dimmed(), stats)), "  ");
        }
    }
    if let Some(open) = open_comments_line(detail) {
        line(format!("  {open}"), "  ");
    }
    for link in link_lines(detail) {
        line(link, LINK_INDENT);
    }
    out.push(notices(detail, width, format));
    if !detail.body.is_empty() {
        out.push_str("\n");
        out.push(body(&detail.body, width, format));
    }
    if !detail.activity.is_empty() {
        out.push(activity(&detail.activity, width, format));
    }
    out
}

/// Priority, review and the other facts about the item that fit on one line, or nothing when
/// there are none.
fn status_line(detail: &TaskDetail) -> Option<String> {
    let summary = &detail.summary;
    let mut status = Vec::new();
    if let Some(priority) = summary.priority {
        status.push(paint(theme::priority(priority), priority));
    }
    status.push(paint(
        theme::text_dimmed(),
        format!("review={}", detail.review),
    ));
    status.push(paint(
        theme::text_dimmed(),
        format!("recovery={}", detail.recovery),
    ));
    if let Some(target) = &summary.target {
        status.push(paint(theme::text_dimmed(), format!("target={target}")));
    }
    if !summary.labels.is_empty() {
        status.push(paint(
            theme::text_dimmed(),
            format!("labels={}", summary.labels.join(",")),
        ));
    }
    if !detail.requires.is_empty() {
        status.push(paint(
            theme::text_dimmed(),
            format!("requires={}", detail.requires.join(",")),
        ));
    }
    if let Some(steps) = summary.steps {
        status.push(format!("steps {}", steps_label(Some(steps))));
    }
    if let Some(review) = &detail.review_status {
        status.push(review_status_label(review));
    }
    if let Some(rounds) = &detail.review_rounds {
        status.push(format!(
            "review rounds {} of {}",
            rounds.rounds, rounds.max_rounds
        ));
    }
    if !summary.blocked_by.is_empty() {
        let ids: Vec<String> = summary
            .blocked_by
            .iter()
            .map(|blocker| id_label(blocker.id))
            .collect();
        status.push(format!("blocked by {}", ids.join(", ")));
    }
    if status.is_empty() {
        None
    } else {
        Some(status.join("  "))
    }
}

/// Where approved work is on its way to the target branch: `checks running · test (2 of 4), 2m`,
/// `queued behind #abc123`.
pub fn merging_label(merging: &MergingView) -> String {
    match merging {
        MergingView::Queued { behind: Some(item) } => format!("queued behind #{}", item.short()),
        MergingView::Queued { behind: None } => "queued, next".to_string(),
        MergingView::Merging => "making the merge".to_string(),
        MergingView::AwaitingChecks { for_ms } => format!(
            "checks wait for a submission's checks, {}",
            crate::text::duration(*for_ms)
        ),
        MergingView::Checking {
            check,
            number,
            of,
            for_ms,
        } => format!(
            "checks running · {check} ({number} of {of}), {}",
            crate::text::duration(*for_ms)
        ),
        MergingView::CheckingTarget { check, for_ms } => format!(
            "checks running · {check} on the target alone, {}",
            crate::text::duration(*for_ms)
        ),
        MergingView::AtOrigin(pull_request) => pull_request.label(),
    }
}

fn review_status_label(review: &ReviewStatusView) -> String {
    let short_commit = wf_core::session::short_commit;
    match review {
        ReviewStatusView::Awaiting {
            steps,
            open,
            approved,
        } => {
            if steps.len() < 2 && approved.is_empty() {
                format!("review: awaiting {}", steps.join(" + "))
            } else if approved.is_empty() {
                format!("review: awaiting {}", open.join(", "))
            } else {
                format!(
                    "review: awaiting {}; {} approved",
                    open.join(", "),
                    approved.join(", ")
                )
            }
        }
        ReviewStatusView::ChangesRequested => "review: changes requested".to_string(),
        ReviewStatusView::RoundLimitReached { rounds } => format!(
            "review: waits for the principal, changes requested again after {}, the round limit",
            wf_core::inbox::round_count(*rounds)
        ),
        ReviewStatusView::Approved {
            commit: Some(commit),
        } => format!("review: approved {}", short_commit(commit)),
        ReviewStatusView::Approved { commit: None } => "review: approved".to_string(),
        ReviewStatusView::Merged { commit } => {
            format!("review: merged {}", short_commit(commit))
        }
    }
}

/// Who created the item and when it was created and last updated.
fn byline(detail: &TaskDetail) -> String {
    [
        paint_actor(&detail.author),
        paint(
            theme::text_dimmed(),
            format!("created {}", short_time(detail.created)),
        ),
        paint(
            theme::text_dimmed(),
            format!("updated {}", short_time(detail.updated)),
        ),
    ]
    .join(&format!(" {} ", paint(theme::text_dimmed(), "·")))
}

/// `2 open: ⧗ c1 blocker by @ada · △ c2 change request by @bo`, or nothing when no comment is open.
fn open_comments_line(detail: &TaskDetail) -> Option<String> {
    if detail.open.is_empty() {
        return None;
    }
    let open: Vec<String> = detail
        .open
        .iter()
        .map(|comment| {
            format!(
                "{} {} {} by {}",
                comment_marker(comment.kind),
                comment.id,
                comment_kind_label(comment.kind),
                paint_actor(&comment.by)
            )
        })
        .collect();
    Some(format!(
        "{} {}",
        paint(theme::warning(), format!("{} open:", detail.open.len())),
        open.join(&format!(" {} ", paint(theme::text_dimmed(), "·")))
    ))
}

/// One `↳` line for each link of the item: what it depends on and requires, what it
/// references and is referenced by, and who it mentions.
fn link_lines(detail: &TaskDetail) -> Vec<String> {
    let mut lines = Vec::new();
    for (label, links) in [
        ("depends on", detail.depends_on.as_slice()),
        ("required by", &detail.required_by),
    ] {
        for link in links {
            let ignored = if link.ignored {
                " [ignored: cycle]"
            } else {
                ""
            };
            lines.push(format!(
                "  ↳ {label} {} \"{}\"{ignored}",
                link_label(link),
                link.title,
            ));
        }
    }
    for reference in &detail.references {
        let link = &reference.item;
        let what = match &reference.comment {
            Some(comment) => format!("{} on ", paint(theme::text_dimmed(), comment)),
            None => String::new(),
        };
        lines.push(format!(
            "  ↳ references {what}{} \"{}\"",
            link_label(link),
            link.title,
        ));
    }
    for backlink in &detail.referenced_by {
        let what = match &backlink.comment {
            Some(comment) => format!("{} ", paint(theme::text_dimmed(), comment)),
            None => String::new(),
        };
        lines.push(format!(
            "  ↳ {what}referenced by {} \"{}\"",
            id_label(backlink.item),
            backlink.title
        ));
    }
    if !detail.mentions.is_empty() {
        let mentions: Vec<String> = detail.mentions.iter().map(paint_actor).collect();
        lines.push(format!("  ↳ mentions {}", mentions.join(" ")));
    }
    lines
}

/// What about an item waits on the principal and what needs attention, in full. Styled, a block
/// under a bar: yellow for what waits, red for failed sessions and the item's flags, each entry
/// under a heading. Raw, one `!` line per entry with what was written about it indented below.
pub(super) fn notices(detail: &TaskDetail, width: Option<usize>, format: Format) -> RenderedText {
    let mut out = RenderedText::default();
    match format {
        Format::Styled(wide_tables) => {
            let mut entries: Vec<Notice> = detail
                .waiting
                .iter()
                .map(|waiting| {
                    let style = match waiting.kind {
                        InboxKind::Recovery
                        | InboxKind::MachineFault
                        | InboxKind::LostPush
                        | InboxKind::UnrelatedTarget
                        | InboxKind::MissingTarget
                        | InboxKind::RewrittenOrigin
                        | InboxKind::CannotMerge => theme::error(),
                        InboxKind::Blocker
                        | InboxKind::PrincipalReview
                        | InboxKind::Mention
                        | InboxKind::Draft
                        | InboxKind::Permission
                        | InboxKind::AtOrigin => theme::attention(),
                    };
                    Notice {
                        style,
                        heading: waiting_heading(waiting),
                        paragraphs: vec![waiting.to_do.clone()],
                        written: written_notices(waiting),
                    }
                })
                .collect();
            if !detail.flags.is_empty() {
                let flags: Vec<String> = detail
                    .flags
                    .iter()
                    .map(|flag| format!("- {flag}"))
                    .collect();
                entries.push(Notice::plain("needs attention", vec![flags.join("\n")]));
            }
            if entries.is_empty() {
                return out;
            }
            out.push_str("\n");
            out.push(notice_box(entries, width, wide_tables));
        }
        Format::Raw => {
            for waiting in &detail.waiting {
                let heading = plain_heading(&waiting_heading(waiting));
                let line = format!("! {heading}: {}", waiting.to_do);
                let _ = writeln!(
                    out,
                    "  {}",
                    paint(theme::warning(), fill(&line, width, "    "))
                );
                for written in written_notices(waiting) {
                    if let Some(heading) = written.heading {
                        let _ = writeln!(out, "    {}:", plain_heading(&heading));
                    }
                    let _ = writeln!(out, "{}", indented(&written.comment.text, "    "));
                }
            }
            for flag in &detail.flags {
                let _ = writeln!(
                    out,
                    "  {}",
                    paint(theme::warning(), fill(&format!("! {flag}"), width, "    "))
                );
            }
        }
    }
    out
}

/// A part of a heading in a notice, which a `·` sets apart from the next.
enum HeadingPart<'a> {
    /// What it is about: `blocker fn6y`.
    About(String),
    /// Someone, after what they have to do with it, and before how that went, if anything:
    /// `from @ada`, `last @ada/coder/bh2m released`.
    Actor {
        relation: &'static str,
        actor: &'a ActorView,
        outcome: Option<&'a str>,
    },
}

/// An entry of a notice box: the style of its bar, its heading, what wf says about it as
/// paragraphs of markdown, and what someone wrote.
struct Notice<'a> {
    style: anstyle::Style,
    heading: Vec<HeadingPart<'a>>,
    paragraphs: Vec<String>,
    written: Vec<WrittenNotice<'a>>,
}

/// A comment shown in a notice, with a heading of its own where that of the notice does not say
/// who wrote it.
struct WrittenNotice<'a> {
    heading: Option<Vec<HeadingPart<'a>>>,
    comment: &'a WrittenView,
}

impl Notice<'_> {
    /// Something wrong that no one wrote about.
    fn plain(heading: &str, paragraphs: Vec<String>) -> Self {
        Notice {
            style: theme::error(),
            heading: vec![HeadingPart::About(heading.to_string())],
            paragraphs,
            written: Vec::new(),
        }
    }
}

/// `blocker fn6y · from @ada/coder/bh2m · waits on @ada`.
fn waiting_heading(waiting: &WaitingView) -> Vec<HeadingPart<'_>> {
    let actor = |relation, actor| HeadingPart::Actor {
        relation,
        actor,
        outcome: None,
    };
    let mut parts = vec![HeadingPart::About(waiting.heading.clone())];
    parts.extend(waiting.from.iter().map(|from| actor("from", from)));
    parts.extend(waiting.waits_on.iter().map(|on| actor("waits on", on)));
    parts.extend(waiting.last_session.iter().map(|last| HeadingPart::Actor {
        relation: "last",
        actor: &last.session,
        outcome: Some(&last.ended),
    }));
    parts
}

fn written_notices(waiting: &WaitingView) -> Vec<WrittenNotice<'_>> {
    let heading_names_author = waiting.from.is_some() || waiting.last_session.is_some();
    waiting
        .written
        .iter()
        .filter(|comment| !comment.text.trim().is_empty())
        .map(|comment| WrittenNotice {
            heading: (!heading_names_author).then(|| {
                vec![
                    HeadingPart::About(format!(
                        "{} {}",
                        comment_kind_label(comment.kind),
                        comment.comment
                    )),
                    HeadingPart::Actor {
                        relation: "from",
                        actor: &comment.by,
                        outcome: None,
                    },
                ]
            }),
            comment,
        })
        .collect()
}

fn plain_heading(parts: &[HeadingPart]) -> String {
    let parts: Vec<String> = parts
        .iter()
        .map(|part| match part {
            HeadingPart::About(about) => about.clone(),
            HeadingPart::Actor {
                relation,
                actor,
                outcome: None,
            } => format!("{relation} {}", actor.label),
            HeadingPart::Actor {
                relation,
                actor,
                outcome: Some(outcome),
            } => format!("{relation} {} {outcome}", actor.label),
        })
        .collect();
    parts.join(" · ")
}

/// The lines of a heading, what it is about in `style`, wrapped to `width`. Each word is styled by
/// itself, so that a line drawn after a bar keeps its style.
fn styled_heading(
    parts: &[HeadingPart],
    style: anstyle::Style,
    width: Option<usize>,
) -> RenderedText {
    let words = |style: anstyle::Style, text: &str| -> String {
        let words: Vec<String> = text.split(' ').map(|word| paint(style, word)).collect();
        words.join(" ")
    };
    let dimmed = theme::text_dimmed();
    let parts: Vec<String> = parts
        .iter()
        .map(|part| match part {
            HeadingPart::About(about) => words(style, about),
            HeadingPart::Actor {
                relation,
                actor,
                outcome,
            } => {
                let named = format!("{} {}", words(dimmed, relation), paint_actor(actor));
                match outcome {
                    Some(outcome) => format!("{named} {}", words(dimmed, outcome)),
                    None => named,
                }
            }
        })
        .collect();
    let separator = format!(" {} ", paint(dimmed, "·"));
    fill(&parts.join(&separator), width, "").into()
}

/// Notices under a bar in their style, each under its heading, everything wrapped to `width` and
/// never cut. An empty line sets apart what someone wrote.
fn notice_box(entries: Vec<Notice>, width: Option<usize>, wide_tables: WideTables) -> RenderedText {
    let mut out = RenderedText::default();
    // The indent, the bar and the space after it.
    let left = 4;
    let inner = width.map(|width| width.saturating_sub(left));
    for (index, notice) in entries.into_iter().enumerate() {
        let bar = paint(notice.style, "┃");
        let empty_line = format!("  {bar}\n");
        let under_bar = |text: &RenderedText| text.indented(left, |line| format!("  {bar} {line}"));
        if index > 0 {
            out.push_str(&empty_line);
        }
        let bold = notice.style.bold();
        out.push(under_bar(&styled_heading(&notice.heading, bold, inner)));
        for paragraph in notice.paragraphs {
            let mut text = markdown::render(&paragraph, inner, "", wide_tables);
            text.trim_end();
            out.push(under_bar(&text));
        }
        for written in notice.written {
            out.push_str(&empty_line);
            if let Some(heading) = &written.heading {
                out.push(under_bar(&styled_heading(heading, bold, inner)));
            }
            let WrittenView { text, mentions, .. } = written.comment;
            let mut text = markdown::render_with_mentions(text, inner, "", wide_tables, mentions);
            text.trim_end();
            out.push(under_bar(&text));
        }
    }
    out
}

/// What is wrong with the machine, or a push that lost, in the notice box of an item without the
/// item: its heading, and what it is and what to do about it.
pub fn machine_notice_for(title: &str, paragraphs: Vec<String>, width: Option<usize>) -> String {
    notice_box(
        vec![Notice::plain(title, paragraphs)],
        width,
        WideTables::Wrapped,
    )
    .into_string()
}

/// A flag of `wf status` alone, in the notice box of an item: its heading, what is wrong, and the
/// commands that fix it, each on a line of its own.
pub fn flag_detail_for(flag: &Flag, width: Option<usize>) -> String {
    let mut paragraphs = vec![flag.what()];
    paragraphs.extend(flag.commands().iter().map(|command| format!("`{command}`")));
    notice_box(
        vec![Notice::plain(flag.heading(), paragraphs)],
        width,
        WideTables::Wrapped,
    )
    .into_string()
}

/// The body, indented by two columns, a step as its markdown: `- [ ] write parser`. Styled, a
/// step is numbered as `(1)[ ] write parser`, the markdown is rendered and wrapped to `width` and
/// a step's text continues under its text.
pub(super) fn body(parts: &[BodyPartView], width: Option<usize>, format: Format) -> RenderedText {
    let mut out = RenderedText::default();
    let mut previous_was_step = false;
    for (index, part) in parts.iter().enumerate() {
        let is_step = matches!(part, BodyPartView::Step { .. });
        if index > 0 {
            out.push_str(if previous_was_step && is_step {
                "\n"
            } else {
                "\n\n"
            });
        }
        match part {
            BodyPartView::Markdown { text } => {
                out.push(markdown_text(text, width, "  ", format));
            }
            BodyPartView::Step { number, done, text } => {
                let checkbox = if *done { "[x]" } else { "[ ]" };
                // Rendered, a step is numbered in parentheses; raw, it is the markdown it was written as.
                let step = match format {
                    Format::Styled(wide_tables) => {
                        let number = paint(theme::text_dimmed(), format!("({number})"));
                        let marker = format!("{number}{checkbox} ");
                        let mut step =
                            markdown::render_after(&marker, text, width, "  ", wide_tables);
                        step.trim_end();
                        step
                    }
                    Format::Raw => indented(&format!("- {checkbox} {text}"), "  ").into(),
                };
                out.push(step);
            }
        }
        previous_was_step = is_step;
    }
    out.push_str("\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_that_references_this_one_several_times_is_listed_once() {
        use wf_core::id::{CommentId, HashId, TaskId};
        use wf_core::item::TaskEntry;
        use wf_core::testing::*;

        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut now = 2_000;
        let mut apply = |state: &mut wf_core::state::State, body| {
            now += 1_000;
            fixture.apply(state, 0, now, body)
        };
        let target: TaskId = apply(&mut state, create("Target")).id().into();
        let note = apply(&mut state, comment(target, "a note to point at"));
        let note = CommentId::from(note.id()).short();
        let mention = format!("see #{}", target.short());
        let mut referencing = |title: &str, body: Option<&str>, comments: &[&str]| -> TaskId {
            let created = match body {
                Some(body) => create_with_body(title, body),
                None => create(title),
            };
            let item: wf_core::id::TaskId = apply(&mut state, created).id().into();
            for text in comments {
                apply(&mut state, comment(item, text));
            }
            item
        };
        let body_only = referencing("Body only", Some(&mention), &[]);
        let everywhere = referencing("Everywhere", Some(&mention), &[&mention, &mention]);
        let one_comment = referencing("One comment", None, &[&mention]);
        let comments_only = referencing("Comments only", None, &[&mention, &mention]);
        let note_and_item = referencing(
            "Note and item",
            Some(&mention),
            &[&format!("see #{}/{note}", target.short())],
        );

        let TaskEntry::Live(item) = state.task(target).unwrap() else {
            panic!()
        };
        let detail = crate::view::task_detail(
            &state,
            fixture.devices[0].key(),
            &state.dependency_graph(),
            &state.inbox(fixture.founder.key()),
            item,
            &[],
            0,
        );
        let shown =
            anstream::adapter::strip_str(task_detail_for(&detail, None, Format::Raw).as_str())
                .to_string();
        let mut backlinks: Vec<&str> = shown
            .lines()
            .filter(|line| line.contains("referenced by"))
            .map(str::trim)
            .collect();
        backlinks.sort();
        let line = |item: TaskId, rest: &str| format!("↳ referenced by #{}{rest}", item.short());
        let mut expected = vec![
            line(body_only, " \"Body only\""),
            line(everywhere, " \"Everywhere\""),
            line(one_comment, " \"One comment\""),
            line(comments_only, " \"Comments only\""),
            line(note_and_item, " \"Note and item\""),
            format!(
                "↳ {note} referenced by #{} \"Note and item\"",
                note_and_item.short()
            ),
        ];
        expected.sort();
        assert_eq!(backlinks, expected);
    }

    #[test]
    fn steps_that_run_at_once_are_told_by_name() {
        let strings = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        let awaiting = |steps: &[&str], open: &[&str], approved: &[&str]| {
            review_status_label(&ReviewStatusView::Awaiting {
                steps: strings(steps),
                open: strings(open),
                approved: strings(approved),
            })
        };
        assert_eq!(
            awaiting(&["agent: review"], &["unnamed"], &[]),
            "review: awaiting agent: review"
        );
        assert_eq!(
            awaiting(
                &["agent security: review", "agent style: review"],
                &["security", "style"],
                &["general"]
            ),
            "review: awaiting security, style; general approved"
        );
    }

    /// An item id that starts with `prefix`.
    fn test_id(prefix: &str) -> wf_core::id::TaskId {
        format!("{prefix:a<52}").parse().unwrap()
    }

    fn detail_with_a_reference(title: &str, referenced: &str) -> TaskDetail {
        let author = crate::view::ActorView {
            kind: crate::view::ActorKind::Agent,
            label: "@ada/coder/bh2m".to_string(),
        };
        TaskDetail {
            summary: crate::view::TaskSummary {
                id: test_id("dm3q4j"),
                title: title.to_string(),
                state: ShownState::Open,
                priority: None,
                readiness: None,
                waiting: None,
                blocked_by: Vec::new(),
                blocking: Vec::new(),
                labels: Vec::new(),
                steps: None,
                bundle: None,
                target: None,
                archived: false,
            },
            body: Vec::new(),
            author,
            created: jiff::Timestamp::UNIX_EPOCH,
            updated: jiff::Timestamp::UNIX_EPOCH,
            review: "manual".to_string(),
            review_status: None,
            review_rounds: None,
            merging: None,
            recovery: "standard".to_string(),
            stats: Default::default(),
            waiting: Vec::new(),
            requires: Vec::new(),
            depends_on: Vec::new(),
            required_by: Vec::new(),
            references: vec![crate::view::ReferenceView {
                item: crate::view::LinkView {
                    id: test_id("kvb7vj").into(),
                    title: referenced.to_string(),
                    state: ItemStateView::Task(ShownState::Open),
                    ignored: false,
                },
                comment: None,
            }],
            referenced_by: Vec::new(),
            mentions: Vec::new(),
            activity: Vec::new(),
            open: Vec::new(),
            flags: Vec::new(),
        }
    }

    #[test]
    fn header_lines_continue_under_their_text() {
        let detail = detail_with_a_reference(
            "Wrap the header of wf task show under its indent",
            "Wrap long activity lines under their indent",
        );
        let shown = anstream::adapter::strip_str(
            task_detail_for(&detail, Some(40), Format::Styled(WideTables::Wrapped)).as_str(),
        )
        .to_string();
        let time = short_time(jiff::Timestamp::UNIX_EPOCH);
        let (date, clock) = time.split_once(' ').unwrap();
        assert_eq!(
            shown,
            format!(
                "○ #dm3q4j (open) Wrap the header of wf\n\
                 \x20                task show under its\n\
                 \x20                indent\n\
                 \x20 review=manual  recovery=standard\n\
                 \x20 @ada/coder/bh2m · created {date}\n\
                 \x20 {clock} · updated {time}\n\
                 \x20 ↳ references ○ #kvb7vj (open) \"Wrap\n\
                 \x20   long activity lines under their\n\
                 \x20   indent\"\n"
            )
        );
        let shown =
            anstream::adapter::strip_str(task_detail_for(&detail, None, Format::Raw).as_str())
                .to_string();
        assert_eq!(
            shown,
            format!(
                "○ #dm3q4j (open) Wrap the header of wf task show under its indent\n\
                 \x20 review=manual  recovery=standard\n\
                 \x20 @ada/coder/bh2m · created {time} · updated {time}\n\
                 \x20 ↳ references ○ #kvb7vj (open) \"Wrap long activity lines under their indent\"\n"
            )
        );
    }

    const BODY: &str = "## Plan\n\nKeep **bold** and `#k3f9` as links.\n\n- one\n- two\n\n```\nlet value = 1;\n```\n\n| who | what it does to the item |\n|-----|--------------------------|\n| ada | renders it               |";

    fn detail_with_a_body() -> TaskDetail {
        let mut detail = detail_with_a_reference("Render", "Other");
        detail.references.clear();
        detail.body = vec![
            BodyPartView::Markdown {
                text: BODY.to_string(),
            },
            BodyPartView::Step {
                number: 1,
                done: true,
                text: "render the **body**".to_string(),
            },
            BodyPartView::Step {
                number: 2,
                done: false,
                text: "render the comments under their line".to_string(),
            },
        ];
        detail
    }

    fn body_of(shown: &str) -> String {
        let plain = anstream::adapter::strip_str(shown).to_string();
        let (_, body) = plain.split_once("\n\n").unwrap();
        body.to_string()
    }

    #[test]
    fn a_body_is_rendered_when_styled() {
        let shown = task_detail_for(
            &detail_with_a_body(),
            Some(30),
            Format::Styled(WideTables::Wrapped),
        )
        .into_string();
        assert!(shown.contains(&paint(theme::text_bold(), "bold")));
        assert!(shown.contains(&paint(theme::text_dimmed(), "(2)")));
        assert_eq!(
            body_of(&shown),
            "  Plan\n\
             \n\
             \x20 Keep bold and #k3f9 as\n\
             \x20 links.\n\
             \n\
             \x20 • one\n\
             \x20 • two\n\
             \n\
             \x20     let value = 1;\n\
             \n\
             \x20 who  what it does to the\n\
             \x20      item\n\
             \x20 ────────────────────────────\n\
             \x20 ada  renders it\n\
             \n\
             \x20 (1)[x] render the body\n\
             \x20 (2)[ ] render the comments\n\
             \x20        under their line\n"
        );
    }

    #[test]
    fn a_body_is_its_markdown_when_raw() {
        let shown = task_detail_for(&detail_with_a_body(), None, Format::Raw).into_string();
        let indented: String = BODY
            .lines()
            .map(|line| match line {
                "" => "\n".to_string(),
                line => format!("  {line}\n"),
            })
            .collect();
        assert_eq!(
            body_of(&shown),
            format!(
                "{indented}\n  - [x] render the **body**\n  - [ ] render the comments under their line\n"
            )
        );
    }

    #[test]
    fn a_comment_is_rendered_under_its_line_at_the_comment_indent() {
        let by = crate::view::ActorView {
            kind: crate::view::ActorKind::Agent,
            label: "@ada/coder/bh2m".to_string(),
        };
        let entry = crate::view::ActivityView {
            at: jiff::Timestamp::UNIX_EPOCH,
            by: by.clone(),
            kind: ActivityKind::Comment,
            summary: "commented".to_string(),
            comment: Some(crate::view::CommentView {
                id: "nn73nn73nn73".to_string(),
                short: "nn73".to_string(),
                kind: CommentKindView::Comment,
                by,
                at: jiff::Timestamp::UNIX_EPOCH,
                session: None,
                step: None,
                resolves: Vec::new(),
                resolved_by: None,
            }),
            text: Some(
                "Chose **this**:\n\n- see `#k3f9`\n\n| a | b |\n|--|--|\n| 1 | **2** |".to_string(),
            ),
            usage: None,
        };
        let (line, text) = activity_entry(
            &entry,
            "  00:27  ",
            Some(60),
            Format::Styled(WideTables::Wrapped),
        );
        assert_eq!(
            anstream::adapter::strip_str(&line).to_string(),
            "  00:27  @ada/coder/bh2m · commented · nn73"
        );
        let table = ["a  b", "────", "1  2"]
            .map(|row| format!("{ACTIVITY_TEXT_INDENT}{row}"))
            .join("\n");
        assert_eq!(
            anstream::adapter::strip_str(text.unwrap().as_str()).to_string(),
            format!(
                "{ACTIVITY_TEXT_INDENT}Chose this:\n\n{ACTIVITY_TEXT_INDENT}• see #k3f9\n\n{table}"
            )
        );
        let source = ["| a | b |", "|--|--|", "| 1 | **2** |"]
            .map(|row| format!("{ACTIVITY_TEXT_INDENT}{row}"))
            .join("\n");
        let (_, text) = activity_entry(&entry, "  00:27  ", None, Format::Raw);
        assert_eq!(
            text.unwrap().as_str(),
            format!(
                "{ACTIVITY_TEXT_INDENT}Chose **this**:\n\n{ACTIVITY_TEXT_INDENT}- see `#k3f9`\n\n{source}"
            )
        );
    }

    /// The lines of the notice box, without the bar.
    fn boxed(shown: &str) -> Vec<String> {
        anstream::adapter::strip_str(shown)
            .to_string()
            .lines()
            .filter_map(|line| line.strip_prefix("  ┃"))
            .map(|line| line.trim().to_string())
            .collect()
    }

    /// A task of the founder, `@ada`, with a session of `@ada/coder` on it.
    struct Noticed {
        fixture: wf_core::testing::Fixture,
        state: wf_core::state::State,
        events: Vec<wf_core::event::Event>,
        now: u64,
        item: wf_core::id::TaskId,
        session: wf_core::id::SessionId,
    }

    impl Noticed {
        fn new() -> Self {
            use wf_core::testing::*;
            let fixture = Fixture::new(1);
            let mut noticed = Self {
                state: fixture.state(),
                fixture,
                events: Vec::new(),
                now: 2_000,
                item: test_id("a"),
                session: wf_core::id::SessionId::from_bytes([0; 32]),
            };
            noticed.apply(define_agent("coder"));
            noticed.item = noticed.apply(create("Build the drone")).id().into();
            noticed.session = noticed
                .apply(start_session("coder", noticed.item))
                .id()
                .into();
            noticed
        }

        fn apply(&mut self, body: wf_core::event::EventBody) -> wf_core::event::Event {
            self.now += 1_000;
            let event = self.fixture.apply(&mut self.state, 0, self.now, body);
            self.events.push(event.clone());
            event
        }

        /// The coder writes `body`, a comment.
        fn coder_says(&mut self, body: wf_core::event::EventBody) -> wf_core::id::CommentId {
            self.now += 1_000;
            let actor = self.fixture.agent_actor("coder", self.session);
            let event = self
                .fixture
                .author_as(&self.state, 0, actor, self.now, body);
            self.state
                .receive(event.clone(), wf_core::state::Trust::Untrusted)
                .unwrap();
            self.events.push(event.clone());
            event.id().into()
        }

        fn coder(&self) -> String {
            format!("@ada/coder/{}", self.session.short())
        }

        /// The item as the principal sees it, with what waits on them.
        fn shown(&self, width: Option<usize>, format: Format) -> String {
            self.shown_with(&self.state.inbox(self.fixture.founder.key()), width, format)
        }

        fn shown_with(
            &self,
            inbox: &[wf_core::inbox::InboxEntry],
            width: Option<usize>,
            format: Format,
        ) -> String {
            let wf_core::item::TaskEntry::Live(live) = self.state.task(self.item).unwrap() else {
                panic!("the item is live")
            };
            let mut detail = crate::view::task_detail(
                &self.state,
                self.fixture.devices[0].key(),
                &self.state.dependency_graph(),
                inbox,
                live,
                &self.events,
                0,
            );
            // Only the notices are looked at, and they come from what waits.
            detail.flags.clear();
            notices(&detail, width, format).into_string()
        }

        /// The lines of the box for `waiting` alone.
        fn boxed_waiting(&self, waiting: wf_core::inbox::Waiting) -> Vec<String> {
            let entry = wf_core::inbox::InboxEntry {
                item: self.item.into(),
                waiting,
            };
            boxed(&self.shown_with(&[entry], Some(200), STYLED))
        }
    }

    const STYLED: Format = Format::Styled(WideTables::Wrapped);

    #[test]
    fn a_blocker_has_a_heading_what_to_do_and_its_text_apart() {
        use wf_core::testing::*;
        let mut noticed = Noticed::new();
        let text = "Which **one**?\n\n- this\n- that";
        let asked = noticed.coder_says(blocker(noticed.item, text)).short();
        let (coder, item) = (noticed.coder(), noticed.item.short());
        assert_eq!(
            boxed(&noticed.shown(Some(100), STYLED)),
            [
                &format!("blocker {asked} · from {coder} · waits on @ada"),
                &format!("answer with wf comment {item} \"...\" --resolve {asked}"),
                "",
                "Which one?",
                "",
                "• this",
                "• that",
            ]
        );

        let narrow = noticed.shown(Some(40), STYLED);
        let plain = anstream::adapter::strip_str(&narrow).to_string();
        for line in plain.lines() {
            assert!(crate::text::display_width(line) <= 40, "{line:?}");
        }
        let lines = boxed(&narrow);
        let heading: Vec<&str> = lines
            .iter()
            .map(String::as_str)
            .take_while(|line| !line.starts_with("answer"))
            .collect();
        assert!(heading.len() > 1, "{lines:?}");
        assert_eq!(
            heading.join(" "),
            format!("blocker {asked} · from {coder} · waits on @ada")
        );

        let raw = noticed.shown(None, Format::Raw);
        assert_eq!(
            anstream::adapter::strip_str(&raw).to_string(),
            format!(
                "  ! blocker {asked} · from {coder} · waits on @ada: answer with `wf comment {item} \"...\" --resolve {asked}`\n    Which **one**?\n\n    - this\n    - that\n"
            )
        );
    }

    #[test]
    fn whom_a_notice_names_is_in_their_color_but_not_what_only_looks_like_a_mention() {
        use wf_core::testing::*;
        let mut noticed = Noticed::new();
        let text = "**Ask @ada** or @ada/coder, not @nobody or `@ada in code`.\n\n```\n@ada in a block\n```";
        noticed.coder_says(blocker(noticed.item, text));
        let principal = |label: &str| paint(theme::principal(), label);
        let agent = |label: &str| paint(theme::agent(), label);
        for width in [40, 100] {
            let shown = noticed.shown(Some(width), STYLED);
            // In the heading and in the text.
            assert_eq!(shown.matches(&principal("@ada")).count(), 2, "{shown:?}");
            assert_eq!(shown.matches(&agent(&noticed.coder())).count(), 1);
            assert_eq!(shown.matches(&agent("@ada/coder")).count(), 1, "{shown:?}");
            assert!(shown.contains("@nobody"));
            assert!(!shown.contains(&principal("@nobody")));
            assert!(!shown.contains(&agent("@nobody")));
            assert!(shown.contains(&paint(theme::text_dimmed(), "@ada in a block")));
        }
        let raw = noticed.shown(None, Format::Raw);
        assert!(!raw.contains(&principal("@ada")), "{raw:?}");
    }

    #[test]
    fn a_mention_and_a_draft_say_their_kind_and_who_it_is_from_once() {
        use wf_core::testing::*;
        let mut noticed = Noticed::new();
        let (coder, item) = (noticed.coder(), noticed.item.short());
        let mention = noticed
            .coder_says(comment(noticed.item, "@ada the API changed"))
            .short();
        assert_eq!(
            boxed(&noticed.shown(Some(200), STYLED)),
            [
                &format!("mention {mention} · from {coder}"),
                &format!(
                    "answer with wf comment {item} \"...\", or mark it read with wf mentions read {item}"
                ),
                "",
                "@ada the API changed",
            ]
        );
        assert_eq!(
            noticed.boxed_waiting(wf_core::inbox::Waiting::Draft),
            [
                "draft · from @ada",
                &format!(
                    "release it with wf task open {item}, edit it, cancel it with wf task cancel {item}, or mark it read with wf inbox read {item}"
                ),
            ],
            "no text, so no empty line"
        );
    }

    #[test]
    fn a_review_has_no_text_and_a_round_limit_the_open_change_requests() {
        use wf_core::inbox::{PrincipalReviewReason, Waiting};
        use wf_core::testing::*;
        let mut noticed = Noticed::new();
        let review = |reason, commit| Waiting::PrincipalReview {
            commit,
            stale: None,
            reason,
        };
        let commit = wf_core::session::CommitId::Git(
            "00112233445566778899aabbccddeeff00112233".parse().unwrap(),
        );
        assert_eq!(
            noticed.boxed_waiting(review(PrincipalReviewReason::Step, Some(commit))),
            [
                &format!("review of {}", commit.short()),
                "wf task diff, then wf review"
            ]
        );
        assert_eq!(
            noticed.boxed_waiting(review(PrincipalReviewReason::Step, None)),
            ["review of work without commits", "read it, then wf review"]
        );

        let first = noticed
            .coder_says(change_request(noticed.item, "Add a test"))
            .short();
        let second: wf_core::id::CommentId = noticed
            .apply(change_request(noticed.item, "Name it"))
            .id()
            .into();
        let limit = PrincipalReviewReason::RoundLimit { rounds: 2 };
        assert_eq!(
            noticed.boxed_waiting(review(limit, Some(commit))),
            [
                "round limit reached after 2 rounds",
                "approve with wf review --approve, send it back with wf review --request-changes, or edit or cancel it",
                "",
                &format!("change request {first} · from {}", noticed.coder()),
                "Add a test",
                "",
                &format!("change request {} · from @ada", second.short()),
                "Name it",
            ]
        );
    }

    #[test]
    fn failed_sessions_name_the_last_with_how_it_ended_and_what_it_wrote() {
        use wf_core::session::{EndReason, SessionRole};
        use wf_core::testing::*;
        let mut noticed = Noticed::new();
        let recovery = |failures| wf_core::inbox::Waiting::Recovery {
            role: SessionRole::Work,
            failures,
            last: noticed.session,
        };
        let (one, two) = (recovery(1), recovery(2));
        noticed.apply(end_session(noticed.session, EndReason::Released));
        let to_do = format!(
            "comment with what to do differently, or wf session start {}",
            noticed.item.short()
        );
        let coder = noticed.coder();
        assert_eq!(
            noticed.boxed_waiting(one),
            [
                format!("a session failed · last {coder} released"),
                to_do.clone()
            ]
        );
        noticed.coder_says(comment(noticed.item, "The relay is down"));
        assert_eq!(
            noticed.boxed_waiting(two),
            [
                &format!("2 sessions failed · last {coder} released"),
                &to_do,
                "",
                "The relay is down",
            ]
        );
    }

    #[test]
    fn an_item_with_nothing_waiting_has_no_box() {
        let shown = task_detail_for(
            &detail_with_a_body(),
            Some(40),
            Format::Styled(WideTables::Wrapped),
        )
        .into_string();
        assert!(boxed(&shown).is_empty(), "{shown}");
    }

    #[test]
    fn an_item_list_marks_an_open_blocker_and_open_change_requests_in_review() {
        use wf_core::id::CommentId;
        use wf_core::item::TaskState;
        use wf_core::testing::*;

        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut now = 2_000;
        let mut apply = |state: &mut wf_core::state::State, body| {
            now += 1_000;
            fixture.apply(state, 0, now, body)
        };
        let mut item = |state: &mut wf_core::state::State, title: &str, to: TaskState| {
            let item: wf_core::id::TaskId = apply(state, create(title)).id().into();
            apply(state, moved(item, to));
            item
        };
        let blocked = item(&mut state, "Asks which database", TaskState::Active);
        let sent_back = item(&mut state, "Changes requested", TaskState::Review);
        let answered = item(&mut state, "Blocker answered", TaskState::Active);
        let reviewed = item(&mut state, "Changes resolved", TaskState::Review);
        let cancelled = item(&mut state, "Question dropped", TaskState::Active);
        item(&mut state, "Nothing open", TaskState::Review);
        apply(&mut state, blocker(cancelled, "Which database?"));
        apply(&mut state, moved(cancelled, TaskState::Cancelled));
        apply(&mut state, blocker(blocked, "Which database?"));
        apply(&mut state, change_request(sent_back, "Add a test"));
        let question = apply(&mut state, blocker(answered, "Which database?"));
        apply(
            &mut state,
            resolving(answered, "SQLite", &[CommentId::from(question.id())]),
        );
        let request = apply(&mut state, change_request(reviewed, "Add a test"));
        apply(
            &mut state,
            resolving(reviewed, "Added", &[CommentId::from(request.id())]),
        );

        let graph = state.dependency_graph();
        let items: Vec<TaskSummary> = state
            .tasks()
            .map(|view| summary(&state, &graph, view))
            .collect();
        let mut icons: Vec<(&str, &str)> = items
            .iter()
            .map(|item| {
                (
                    item_icon(item.state, item.readiness, item.waiting),
                    item.title.as_str(),
                )
            })
            .collect();
        icons.sort_by_key(|(_, title)| *title);
        assert_eq!(
            icons,
            [
                ("⧗", "Asks which database"),
                ("◐", "Blocker answered"),
                ("△", "Changes requested"),
                ("◎", "Changes resolved"),
                ("◎", "Nothing open"),
                ("✗", "Question dropped"),
            ]
        );
    }

    #[test]
    fn work_in_review_is_told_apart_by_whether_it_waits_for_a_verdict() {
        use wf_core::item::TaskState;
        use wf_core::session::Verdict;
        use wf_core::testing::*;
        use wf_daemon::{CannotMerge, MachineFaults};

        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut now = 2_000;
        let mut apply = |state: &mut wf_core::state::State, body| {
            now += 1_000;
            fixture.apply(state, 0, now, body)
        };
        apply(&mut state, define_agent("coder"));
        let commit: wf_core::session::CommitId =
            wf_core::session::CommitId::Git("01".repeat(20).parse().unwrap());
        let mut submitted = |state: &mut wf_core::state::State, title: &str, level: &str| {
            let task: wf_core::id::TaskId = apply(state, create_reviewed(title, level)).id().into();
            let session = apply(state, start_session("coder", task)).id().into();
            apply(state, moved(task, TaskState::Review));
            apply(state, submit_session(session, commit));
            task
        };
        submitted(&mut state, "Awaits a verdict", "manual");
        let approved = submitted(&mut state, "Approved", "manual");
        submitted(&mut state, "Needs no review", "none");
        let blocked = submitted(&mut state, "Held up by a blocker", "none");
        let failing = submitted(&mut state, "Merge fails", "none");
        apply(
            &mut state,
            verdict(approved, Some(commit), Verdict::Approve),
        );
        apply(&mut state, blocker(blocked, "`test` fails on main too"));
        let faults = MachineFaults {
            cannot_merge: vec![CannotMerge {
                item: failing,
                commit,
                since_ms: 1_000,
                why: "the ref is locked".to_string(),
                failures: 1,
                retry_ms: 11_000,
            }],
            ..MachineFaults::default()
        };

        let graph = state.dependency_graph();
        let items: Vec<TaskSummary> = state
            .tasks()
            .map(|view| {
                let mut item = summary(&state, &graph, view);
                item.set_cannot_merge(&faults);
                item
            })
            .collect();
        let groups = group_tasks(TaskGrouping::State, items);
        let shown: Vec<(String, Vec<(&str, &str)>)> = groups
            .iter()
            .map(|group| {
                let mut items: Vec<(&str, &str)> = group
                    .tasks
                    .iter()
                    .map(|item| {
                        let icon = item_icon(item.state, item.readiness, item.waiting);
                        (item.title.as_str(), icon)
                    })
                    .collect();
                items.sort_unstable();
                (group_heading(TaskGrouping::State, group), items)
            })
            .collect();
        assert_eq!(shown.len(), 2, "{shown:?}");
        assert!(shown[0].0.contains("◎ review") && shown[0].0.contains("(1)"));
        assert_eq!(shown[0].1, [("Awaits a verdict", "◎")]);
        assert!(shown[1].0.contains("◕ merging") && shown[1].0.contains("(4)"));
        assert_eq!(
            shown[1].1,
            [
                ("Approved", "◕"),
                ("Held up by a blocker", "⧗"),
                ("Merge fails", "!"),
                ("Needs no review", "◕"),
            ]
        );
    }
}
