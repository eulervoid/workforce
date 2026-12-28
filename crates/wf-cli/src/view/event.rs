//! Events, as `wf log` and the dashboard show them.

use std::collections::HashMap;

use jiff::Timestamp;
use serde::Serialize;
use wf_core::activity::Entry;
use wf_core::event::{
    BundleChange, Change, CheckOutcome, CheckRun, CheckStage, Event, EventBody, InviteKind,
};
use wf_core::hold::HoldScope;
use wf_core::id::{CommentId, HashId, ItemId, SessionId};
use wf_core::identity::DeviceKey;
use wf_core::item::TaskEntry;
use wf_core::session::{EndReason, Verdict};
use wf_core::state::State;
use wf_core::usage::{ToolTime, Usage};

use super::detail::{ActivityKind, ActivityView, activity_views};
use super::timestamp;
use crate::text;

/// One line of `wf log --follow` and the event stream of the dashboard: what an event did, and to which item.
#[derive(Serialize)]
pub struct EventLineView {
    pub event: String,
    pub item: Option<ItemId>,
    pub title: Option<String>,
    #[serde(flatten)]
    pub activity: ActivityView,
}

/// What the `new` events did, one line for each thing, read against `item_events`: for an item,
/// the events known so far that can show in its activity (more do no harm), which it needs.
pub fn event_lines<'a>(
    state: &State,
    own: DeviceKey,
    item_events: &dyn Fn(ItemId) -> &'a [Event],
    new: &[Event],
) -> Vec<EventLineView> {
    let mut lines = Vec::new();
    // The activity of an item is worked out from its events: once for each item, not each event.
    let mut activities: HashMap<ItemId, Vec<Entry>> = HashMap::new();
    for event in new {
        let live = state
            .item_of(event)
            .and_then(|id| state.item(id))
            .filter(|item| item.archived_at().is_none());
        match live {
            Some(item) => {
                let entries: Vec<Entry> = activities
                    .entry(item.id())
                    .or_insert_with(|| state.activity(item.id(), item_events(item.id())))
                    .iter()
                    .filter(|entry| entry.event == event.id())
                    .cloned()
                    .collect();
                let body = match state.task_id(item.id()).and_then(|task| state.task(task)) {
                    Some(TaskEntry::Live(task)) => task.body(),
                    Some(TaskEntry::Archived(_)) | None => item.written_body().clone(),
                };
                for activity in activity_views(state, own, item, &body, &entries) {
                    lines.push(EventLineView {
                        event: event.id().to_string(),
                        item: Some(item.id()),
                        title: Some(item.title().to_string()),
                        activity,
                    });
                }
            }
            None => lines.push(EventLineView {
                event: event.id().to_string(),
                item: state.item_of(event),
                title: None,
                activity: ActivityView {
                    at: timestamp(event.content.hlc),
                    by: super::actor_view(state, &event.content.actor),
                    kind: ActivityKind::Workforce,
                    summary: describe(&event.content.body),
                    comment: None,
                    text: None,
                    usage: None,
                },
            }),
        }
    }
    lines
}

/// One event of `wf log`.
#[derive(Serialize)]
pub struct EventView {
    pub id: String,
    pub seq: u64,
    pub device: String,
    pub actor: String,
    pub at: Timestamp,
    pub kind: String,
    /// The item the event is about, and its title.
    pub item: Option<ItemId>,
    pub title: Option<String>,
    pub summary: String,
    /// How a review or a session came out.
    pub outcome: Option<OutcomeView>,
    pub verified: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeView {
    Reviewed {
        /// The commit judged; `None` for work submitted without commits.
        commit: Option<String>,
        verdict: VerdictView,
        /// The text of the comment that says why.
        because: Option<String>,
    },
    SessionEnded {
        session: SessionId,
        /// `submitted`, `released`, `failed` and so on.
        reason: &'static str,
        /// The commit submitted, for a submission with commits.
        commit: Option<String>,
        because: Option<String>,
    },
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictView {
    Approve,
    RequestChanges,
    Escalate,
}

impl From<Verdict> for VerdictView {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Approve => VerdictView::Approve,
            Verdict::RequestChanges => VerdictView::RequestChanges,
            Verdict::Escalate => VerdictView::Escalate,
        }
    }
}

pub fn describe(body: &EventBody) -> String {
    match body {
        EventBody::Genesis(signed) => format!("workforce \"{}\"", signed.statement.name),
        EventBody::PolicySet(_) => "policy replaced".to_string(),
        EventBody::WorkforceRenamed(signed) => format!("renamed to \"{}\"", signed.statement.name),
        EventBody::AgentDefined(defined) => format!("{} on {}", defined.name, defined.harness),
        EventBody::AgentRemoved(removed) => format!("{} removed", removed.name),
        EventBody::InviteCreated(signed) => match &signed.statement.kind {
            InviteKind::Device => "device invite".to_string(),
            InviteKind::Member { handle } => format!("member invite for @{handle}"),
            InviteKind::Replacement { .. } => "invite that replaces a member's key".to_string(),
        },
        EventBody::DeviceBound(_) => "device bound".to_string(),
        EventBody::MemberJoined(_) => "member joined".to_string(),
        EventBody::DeviceProfile(profile) => format!("device \"{}\"", profile.name),
        EventBody::ForkAnnounced(announced) => format!("forked to {}", announced.statement.to),
        EventBody::TaskCreated(created) => format!("task \"{}\"", created.title),
        EventBody::TaskEdited(edited) => {
            let fields: Vec<&str> = edited
                .changes
                .iter()
                .map(|change| match change {
                    Change::Title(_) => "title",
                    Change::Body(_) => "body",
                    Change::Priority(_) => "priority",
                    Change::Labels(_) => "labels",
                    Change::Requires(_) => "requires",
                    Change::ReviewLevel(_) => "review",
                    Change::RecoveryLevel(_) => "recovery",
                    Change::StepDone { .. } => "step",
                    Change::Bundle(_) => "bundle",
                    Change::Target(_) => "target",
                })
                .collect();
            format!("{} {}", item_label(&edited.task), fields.join(", "))
        }
        EventBody::TaskMoved(moved) => match moved.by_session {
            Some(session) => format!(
                "{} -> {} for session {}",
                item_label(&moved.task),
                moved.to,
                session.short()
            ),
            None => format!("{} -> {}", item_label(&moved.task), moved.to),
        },
        EventBody::TaskLinked(linked) => match &linked.depends_on {
            wf_core::crdt::SetChange::Add(target) => {
                format!(
                    "{} depends on {}",
                    item_label(&linked.task),
                    item_label(target)
                )
            }
            wf_core::crdt::SetChange::Remove { value, .. } => {
                format!(
                    "{} no longer depends on {}",
                    item_label(&linked.task),
                    item_label(value)
                )
            }
        },
        EventBody::BundleCreated(created) => format!("bundle \"{}\"", created.title),
        EventBody::BundleEdited(edited) => {
            let fields: Vec<&str> = edited
                .changes
                .iter()
                .map(|change| match change {
                    BundleChange::Title(_) => "title",
                    BundleChange::Body(_) => "body",
                    BundleChange::Priority(_) => "priority",
                    BundleChange::Target(_) => "target",
                })
                .collect();
            format!("{} {}", item_label(&edited.bundle), fields.join(", "))
        }
        EventBody::BundleMoved(moved) => format!("{} -> {}", item_label(&moved.bundle), moved.to),
        EventBody::ItemArchived(reference) => format!("{} archived", item_label(&reference.item)),
        EventBody::ItemUnarchived(reference) => {
            format!("{} unarchived", item_label(&reference.item))
        }
        EventBody::Commented(comment) => format!("{} commented", item_label(&comment.item)),
        EventBody::SessionStarted(started) => {
            format!("{} started on {}", started.agent, item_label(&started.task))
        }
        EventBody::SessionEnded(ended) => format!(
            "session {} ended: {}",
            ended.session.short(),
            ended.reason.name()
        ),
        EventBody::SessionUsage(counted) => format!(
            "session {} used {}",
            counted.session.short(),
            describe_usage(&counted.usage)
        ),
        EventBody::SessionTime(counted) => format!(
            "session {} ran tools for {}",
            counted.session.short(),
            describe_tool_time(&counted.tool_time)
        ),
        EventBody::Reviewed(review) => {
            let verdict = match review.verdict {
                Verdict::Approve => "approved",
                Verdict::RequestChanges => "changes requested",
                Verdict::Escalate => "escalated",
            };
            format!("{} reviewed: {verdict}", item_label(&review.task))
        }
        EventBody::Merged(merged) => match merged.onto {
            Some(onto) => format!(
                "{} merged into {} as {} onto {}",
                item_label(&merged.task),
                merged.target,
                merged.commit,
                onto.short()
            ),
            None => format!(
                "{} merged into {} as {}",
                item_label(&merged.task),
                merged.target,
                merged.commit
            ),
        },
        EventBody::TargetMoved(moved) => {
            format!(
                "{} moved to {} onto {}",
                moved.target,
                moved.commit,
                moved.onto.short()
            )
        }
        EventBody::MergeClaimed(claimed) => format!(
            "{} merge of {} claimed",
            item_label(&claimed.task),
            claimed.commit.short()
        ),
        EventBody::CheckRun(run) => {
            format!(
                "{} checked {}",
                item_label(&run.task),
                describe_check_run(run)
            )
        }
        EventBody::MentionsRead(read) => format!(
            "{} mentions read up to {}",
            item_label(&read.item),
            read.up_to.short()
        ),
        EventBody::DraftRead(read) => format!("{} draft read", item_label(&read.item)),
        EventBody::HoldPlaced(placed) => {
            let scope = match placed.scope {
                HoldScope::Workforce => "workforce".to_string(),
                HoldScope::Device(device) => format!("device {}", device.fmt_short()),
            };
            match &placed.note {
                Some(note) => format!("{scope} held: {note}"),
                None => format!("{scope} held"),
            }
        }
        EventBody::HoldLifted(lifted) => format!("hold {} lifted", lifted.hold.short()),
        EventBody::DeviceRemoved(signed) => {
            format!("device {} removed", signed.statement.device.fmt_short())
        }
        EventBody::OwnerAdded(signed) => {
            format!("{} is an owner", signed.statement.principal.fmt_short())
        }
        EventBody::OwnerRemoved(signed) => {
            format!(
                "{} is no longer an owner",
                signed.statement.principal.fmt_short()
            )
        }
        EventBody::MemberRemoved(signed) => {
            format!("member {} removed", signed.statement.principal.fmt_short())
        }
        EventBody::Unknown { tag, .. } => {
            format!("unknown body {tag}")
        }
    }
}

/// `9 turns in 1h02m, 23.8M tokens, $14.42 estimated (7 of 9 turns), 120 tool calls, 7 failed`:
/// for how many turns tokens and cost are known, when the harness left some out.
pub fn describe_usage(usage: &Usage) -> String {
    let known = |without: u32| match without {
        0 => String::new(),
        without => format!(
            " ({} of {} turns)",
            text::count(u64::from(usage.turns.saturating_sub(without))),
            text::count(u64::from(usage.turns))
        ),
    };
    let turns = match usage.turns {
        1 => "1 turn".to_string(),
        turns => format!("{} turns", text::count(u64::from(turns))),
    };
    let mut parts = vec![format!("{turns} in {}", text::duration(usage.turn_time_ms))];
    if usage.tokens.is_empty() {
        parts.push("tokens not reported".to_string());
    } else {
        parts.push(format!(
            "{} tokens{}",
            text::tokens(usage.total_tokens().sum()),
            known(usage.turns_without_tokens)
        ));
    }
    if usage.cost.is_empty() {
        parts.push("cost not reported".to_string());
    }
    for (currency, micros) in &usage.cost {
        parts.push(format!(
            "{} estimated{}",
            text::cost(*micros as f64 / 1_000_000.0, currency),
            known(usage.turns_without_cost)
        ));
    }
    parts.push(match usage.tool_calls {
        1 => "1 tool call".to_string(),
        calls => format!("{} tool calls", text::count(u64::from(calls))),
    });
    if usage.failed_tool_calls > 0 {
        parts.push(format!(
            "{} failed",
            text::count(u64::from(usage.failed_tool_calls))
        ));
    }
    parts.join(", ")
}

/// `at submission: fmt 1.2s passed, clippy skipped, test 3m failed (2m on the target), after 1m
/// waiting for the check worktree`.
pub fn describe_check_run(run: &CheckRun) -> String {
    let stage = match run.stage {
        CheckStage::Submission { .. } => "at submission",
        CheckStage::Merge => "at the merge",
    };
    let checks: Vec<String> = run
        .checks
        .iter()
        .map(|check| {
            let outcome = match check.outcome {
                CheckOutcome::Passed { ms } => format!("{} passed", text::duration(ms)),
                CheckOutcome::Failed { ms, target_ms } => match target_ms {
                    Some(target_ms) => format!(
                        "{} failed ({} on the target)",
                        text::duration(ms),
                        text::duration(target_ms)
                    ),
                    None => format!("{} failed", text::duration(ms)),
                },
                CheckOutcome::TimedOut { ms } => format!("{} timed out", text::duration(ms)),
                CheckOutcome::Skipped => "skipped, passed on the same tree".to_string(),
            };
            format!("{} {outcome}", check.name)
        })
        .collect();
    let mut described = format!("{stage}: {}", checks.join(", "));
    if run.waited_ms > 0 {
        described.push_str(&format!(
            ", after {} waiting for the check worktree",
            text::duration(run.waited_ms)
        ));
    }
    described
}

/// The commands named by [`describe_tool_time`] and in `wf stats`, the longest first.
pub const TOP_COMMANDS: usize = 3;

/// `1h45m (cargo test 1h02m, cargo build 18m, git 6m, ...)`: the time tools ran, and the
/// commands that ran longest.
pub fn describe_tool_time(tool_time: &ToolTime) -> String {
    let total = text::duration(tool_time.total_ms);
    match top_commands(&tool_time.by_command) {
        Some(commands) => format!("{total} ({commands})"),
        None => total,
    }
}

/// `cargo test 1h02m, cargo build 18m, git 6m, ...`: the [`TOP_COMMANDS`] commands that ran
/// longest, and `...` when there are more. `None` without commands.
pub fn top_commands<'a>(
    by_command: impl IntoIterator<Item = (&'a String, &'a u64)>,
) -> Option<String> {
    let mut commands: Vec<(&String, u64)> = by_command
        .into_iter()
        .map(|(command, millis)| (command, *millis))
        .collect();
    if commands.is_empty() {
        return None;
    }
    commands.sort_by(|(a, a_millis), (b, b_millis)| b_millis.cmp(a_millis).then(a.cmp(b)));
    let mut parts: Vec<String> = commands
        .iter()
        .take(TOP_COMMANDS)
        .map(|(command, millis)| format!("{command} {}", text::duration(*millis)))
        .collect();
    if commands.len() > TOP_COMMANDS {
        parts.push("...".to_string());
    }
    Some(parts.join(", "))
}

/// `comments` holds the text of the comments in the log, for the comment that says why.
pub fn event_view(
    state: &State,
    event: &Event,
    verified: bool,
    comments: &HashMap<CommentId, String>,
) -> EventView {
    let item = state.item_of(event);
    let because = |comment: Option<CommentId>| comment.and_then(|id| comments.get(&id).cloned());
    let outcome = match &event.content.body {
        EventBody::Reviewed(review) => Some(OutcomeView::Reviewed {
            commit: review.commit.map(|commit| commit.to_string()),
            verdict: review.verdict.into(),
            because: because(review.because),
        }),
        EventBody::SessionEnded(ended) => Some(OutcomeView::SessionEnded {
            session: ended.session,
            reason: ended.reason.name(),
            commit: match ended.reason {
                EndReason::Submitted => ended.head.map(|commit| commit.to_string()),
                EndReason::Reviewed
                | EndReason::Supervised
                | EndReason::Released
                | EndReason::TimedOut
                | EndReason::Failed
                | EndReason::Cancelled
                | EndReason::Interrupted
                | EndReason::Diagnosed
                | EndReason::MachineFault(_)
                | EndReason::LeaseExpired
                | EndReason::Outclaimed
                | EndReason::DeviceRemoved => None,
            },
            because: because(ended.because),
        }),
        EventBody::Genesis(_)
        | EventBody::PolicySet(_)
        | EventBody::WorkforceRenamed(_)
        | EventBody::AgentDefined(_)
        | EventBody::AgentRemoved(_)
        | EventBody::InviteCreated(_)
        | EventBody::DeviceBound(_)
        | EventBody::MemberJoined(_)
        | EventBody::DeviceProfile(_)
        | EventBody::ForkAnnounced(_)
        | EventBody::TaskCreated(_)
        | EventBody::TaskEdited(_)
        | EventBody::TaskMoved(_)
        | EventBody::TaskLinked(_)
        | EventBody::BundleCreated(_)
        | EventBody::BundleEdited(_)
        | EventBody::BundleMoved(_)
        | EventBody::ItemArchived(_)
        | EventBody::ItemUnarchived(_)
        | EventBody::Commented(_)
        | EventBody::SessionStarted(_)
        | EventBody::Merged(_)
        | EventBody::TargetMoved(_)
        | EventBody::MergeClaimed(_)
        | EventBody::CheckRun(_)
        | EventBody::SessionUsage(_)
        | EventBody::SessionTime(_)
        | EventBody::MentionsRead(_)
        | EventBody::DraftRead(_)
        | EventBody::HoldPlaced(_)
        | EventBody::HoldLifted(_)
        | EventBody::DeviceRemoved(_)
        | EventBody::OwnerAdded(_)
        | EventBody::OwnerRemoved(_)
        | EventBody::MemberRemoved(_)
        | EventBody::Unknown { .. } => None,
    };
    EventView {
        id: event.id().to_string(),
        seq: event.content.seq,
        device: event.content.author.fmt_short(),
        actor: state.actor_label(&event.content.actor),
        at: timestamp(event.content.hlc),
        kind: event.content.body.name().to_string(),
        item,
        title: item
            .and_then(|id| state.item(id))
            .map(|item| item.title().to_string()),
        summary: describe(&event.content.body),
        outcome,
        verified,
    }
}

/// The text of each comment in `events`.
pub fn comment_texts(events: &[Event]) -> HashMap<CommentId, String> {
    events
        .iter()
        .filter_map(|event| {
            let EventBody::Commented(comment) = &event.content.body else {
                return None;
            };
            Some((event.id().into(), comment.text_with_lines()))
        })
        .collect()
}

/// `#k3f7a2`: an item, a task or a bundle, as text names it.
fn item_label(id: &impl HashId) -> String {
    format!("#{}", id.short())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use wf_core::usage::Tokens;

    use super::*;

    #[test]
    fn a_count_says_for_how_many_turns_its_cost_is_known() {
        let mut usage = Usage {
            counting: 1,
            cost: BTreeMap::from([("USD".to_string(), 14_416_918)]),
            turns: 9,
            turns_without_cost: 2,
            turn_time_ms: 62 * 60_000,
            tool_calls: 120,
            failed_tool_calls: 7,
            ..Usage::default()
        };
        usage.add_tokens(
            Some("claude-opus-5-5"),
            Tokens {
                input: 262,
                output: 122_513,
                cache_read: 23_392_234,
                cache_write: 275_024,
                ..Tokens::default()
            },
        );
        assert_eq!(
            describe_usage(&usage),
            "9 turns in 1h02m, 23.8M tokens, $14.42 estimated (7 of 9 turns), 120 tool calls, 7 failed"
        );
        let one_call = Usage {
            tool_calls: 1,
            ..Usage::default()
        };
        assert!(describe_usage(&one_call).ends_with(", 1 tool call"));
        let unreported = Usage {
            turns: 1,
            turns_without_tokens: 1,
            turns_without_cost: 1,
            ..Usage::default()
        };
        assert_eq!(
            describe_usage(&unreported),
            "1 turn in 0.0s, tokens not reported, cost not reported, 0 tool calls"
        );
    }
}
