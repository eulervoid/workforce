//! What the work took and used: the counts line of an item, and `wf stats`.

use super::item::item_label;
use super::table::table;
use super::text::*;
use crate::theme;
use crate::view::*;
use wf_core::stats::{CheckStats, ItemStats, ItemTime, ProjectStats, TimeStats, UsageStats};

/// `wf stats`: what all sessions used and how this week went, then a table of the agents and one
/// of the items worked on.
pub fn stats(view: &StatsView) -> String {
    if view.items.is_empty() {
        return "no items were worked on\n".to_string();
    }
    let mut out = String::new();
    let mut workforce = vec!["all sessions".to_string()];
    workforce.extend(usage_stats(&view.workforce.usage));
    out.push_str(&format!("{}\n", workforce.join(" · ")));
    if let Some(time) = turn_time(&view.workforce.usage) {
        out.push_str(&format!("{time}\n"));
    }
    out.push_str(&format!("{}\n\n", this_week(&view.workforce).join(" · ")));
    out.push_str(&agents(&view.agents));
    out.push('\n');
    out.push_str(&items(&view.items));
    out
}

/// `this week: 5 done`, `3h05m start to done`, `$3.10 estimated a done item`, `1 done item of
/// unknown cost`, `2 of 9 attempts failed` and `0.5 change requests a merge`, leaving out what
/// there is nothing to say about.
pub fn this_week(stats: &ProjectStats) -> Vec<String> {
    let mut parts = vec![format!("this week: {} done", stats.done_lately)];
    if let Some(lead) = stats.median_lead_ms {
        parts.push(format!("{} start to done", crate::text::duration(lead)));
    }
    for (currency, micros) in &stats.median_done_cost {
        parts.push(format!("{} estimated a done item", cost(*micros, currency)));
    }
    if stats.done_cost_unknown > 0 {
        parts.push(format!(
            "{} of unknown cost",
            count(stats.done_cost_unknown, "done item", "done items")
        ));
    }
    if stats.attempts > 0 {
        parts.push(format!(
            "{} of {} attempts failed",
            stats.failed_attempts, stats.attempts
        ));
    }
    if stats.merged > 0 {
        let per_merge = stats.change_requests as f64 / stats.merged as f64;
        parts.push(format!("{per_merge:.1} change requests a merge"));
    }
    parts
}

fn agents(views: &[AgentStatsView]) -> String {
    let mut table = table(&[
        "AGENT",
        "SESSIONS",
        "FINISHED",
        "FAILED",
        "TOKENS",
        "COST (ESTIMATED)",
        "IN TURNS",
        "MODEL",
        "TOOLS",
        "TOOL CALLS",
        "TOP COMMANDS",
    ]);
    for view in views {
        let usage = &view.stats.usage;
        let time = &usage.time;
        table.add_row([
            view.agent.clone(),
            sessions_cell(view.stats.sessions, usage),
            view.stats.finished.to_string(),
            view.stats.failed.to_string(),
            tokens_cell(usage),
            cost_cell(usage),
            turn_time_cell(usage),
            time_cell(time, || crate::text::duration(time.model_time_ms())),
            time_cell(time, || crate::text::duration(time.tool_time_ms)),
            tool_calls_cell(usage),
            time_cell(time, || {
                top_commands(&time.by_command).unwrap_or_else(|| paint(theme::text_dimmed(), "-"))
            }),
        ]);
    }
    format!("{table}\n")
}

fn items(views: &[ItemStatsView]) -> String {
    let mut table = table(&[
        "ITEM",
        "SESSIONS",
        "SUBMISSIONS",
        "CHANGE REQUESTS",
        "TO DONE",
        "TOKENS",
        "COST (ESTIMATED)",
        "TITLE",
    ]);
    for view in views {
        let suffix = if view.archived { " · archived" } else { "" };
        table.add_row([
            item_label(view.item.id, view.item.state, None, None, suffix),
            sessions_cell(view.stats.sessions, &view.stats.usage),
            view.stats.submissions.to_string(),
            view.stats.change_requests.to_string(),
            view.stats
                .lead_ms
                .map_or_else(|| paint(theme::text_dimmed(), "-"), crate::text::duration),
            tokens_cell(&view.stats.usage),
            cost_cell(&view.stats.usage),
            view.item.title.clone(),
        ]);
    }
    format!("{table}\n")
}

/// `14`, or `14, 2 not counted` when some have no count yet.
fn sessions_cell(sessions: usize, usage: &UsageStats) -> String {
    match usage.uncounted {
        0 => sessions.to_string(),
        uncounted => format!("{sessions}, {uncounted} not counted"),
    }
}

/// A dash when no session was counted.
fn not_counted(usage: &UsageStats, cell: impl FnOnce() -> String) -> String {
    match usage.counted {
        0 => paint(theme::text_dimmed(), "-"),
        _ => cell(),
    }
}

fn tokens_cell(usage: &UsageStats) -> String {
    not_counted(usage, || {
        format!(
            "{}{}",
            crate::text::tokens(usage.tokens.sum()),
            unreported(usage.turns_without_tokens)
        )
    })
}

fn cost_cell(usage: &UsageStats) -> String {
    not_counted(usage, || {
        if usage.cost.is_empty() {
            return match usage.turns_without_cost {
                // No turn, so nothing to cost.
                0 => paint(theme::text_dimmed(), "-"),
                _ => "not reported".to_string(),
            };
        }
        let costs: Vec<String> = usage
            .cost
            .iter()
            .map(|(currency, micros)| cost(*micros, currency))
            .collect();
        format!(
            "{}{}",
            costs.join(" · "),
            unreported(usage.turns_without_cost)
        )
    })
}

fn turn_time_cell(usage: &UsageStats) -> String {
    not_counted(usage, || crate::text::duration(usage.turn_time_ms))
}

/// A dash when no session's time was counted.
fn time_cell(time: &TimeStats, cell: impl FnOnce() -> String) -> String {
    match time.counted {
        0 => paint(theme::text_dimmed(), "-"),
        _ => cell(),
    }
}

fn tool_calls_cell(usage: &UsageStats) -> String {
    not_counted(usage, || match usage.failed_tool_calls {
        0 => usage.tool_calls.to_string(),
        failed => format!("{}, {failed} failed", usage.tool_calls),
    })
}

/// The lines of [`item_stats`], [`turn_time`], [`check_runs`] and [`item_time`], those with
/// something to say.
pub fn item_stats_lines(stats: &ItemStats) -> Vec<String> {
    let mut lines = vec![item_stats(stats)];
    lines.extend(turn_time(&stats.usage));
    lines.extend(check_runs(&stats.checks));
    lines.push(item_time(&stats.time));
    lines
}

/// `time in turns 2h10m: model 25m · tools 1h45m (cargo test 1h02m, cargo build 18m, git 6m,
/// ...)`, and for how many counted sessions it is not known, as for those counted before tool
/// time was. The model's time is what no tool ran; the harness does not split its thinking from
/// its writing. `None` when nothing is known and nothing is missing but for sessions not counted at
/// all, which [`usage_stats`] names.
pub fn turn_time(usage: &UsageStats) -> Option<String> {
    let time = &usage.time;
    let mut parts = Vec::new();
    if time.counted > 0 {
        // Commands that ran at the same time each count it, and the tools once.
        let commands_ms = time
            .by_command
            .values()
            .fold(0u64, |sum, millis| sum.saturating_add(*millis));
        let overlap = if commands_ms > time.tool_time_ms {
            "; commands at the same time count in each"
        } else {
            ""
        };
        let tools = match top_commands(&time.by_command) {
            Some(commands) => format!(
                "tools {} ({commands}{overlap})",
                crate::text::duration(time.tool_time_ms)
            ),
            None => format!("tools {}", crate::text::duration(time.tool_time_ms)),
        };
        parts.push(format!(
            "time in turns {}: model {}",
            crate::text::duration(time.turn_time_ms),
            crate::text::duration(time.model_time_ms())
        ));
        parts.push(tools);
    }
    // Those not counted at all are named with what they used.
    let without_time = time.uncounted.saturating_sub(usage.uncounted);
    if without_time > 0 {
        parts.push(format!(
            "time not counted yet for {}",
            count(without_time, "session", "sessions")
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// `checks 3 runs in 12m (2 at submission, 1 at the merge): test 9m, clippy 2m · 2 skipped,
/// passed on the same tree · 1m waiting for the check worktree`. `None` without a run.
pub fn check_runs(checks: &CheckStats) -> Option<String> {
    let runs = checks.at_submission + checks.at_merge;
    if runs == 0 {
        return None;
    }
    let mut first = format!(
        "checks {} in {} ({} at submission, {} at the merge)",
        count(runs, "run", "runs"),
        crate::text::duration(checks.ran_ms),
        checks.at_submission,
        checks.at_merge
    );
    let mut by_check: Vec<_> = checks.by_check.iter().collect();
    by_check.sort_by(|(a, a_ms), (b, b_ms)| b_ms.cmp(a_ms).then(a.cmp(b)));
    if !by_check.is_empty() {
        let each: Vec<String> = by_check
            .iter()
            .map(|(name, ms)| format!("{name} {}", crate::text::duration(**ms)))
            .collect();
        first.push_str(&format!(": {}", each.join(", ")));
    }
    let mut parts = vec![first];
    if checks.skipped > 0 {
        parts.push(format!(
            "{} skipped, passed on the same tree",
            checks.skipped
        ));
    }
    if checks.waited_ms > 0 {
        parts.push(format!(
            "{} waiting for the check worktree",
            crate::text::duration(checks.waited_ms)
        ));
    }
    Some(parts.join(" · "))
}

/// `item 2h before its first session · 3h in sessions · 1h waiting on a principal · 20m from
/// approval to merge`.
pub fn item_time(time: &ItemTime) -> String {
    let mut parts = vec![
        format!(
            "item {} before its first session",
            crate::text::duration(time.before_sessions_ms)
        ),
        format!("{} in sessions", crate::text::duration(time.in_sessions_ms)),
    ];
    if time.waiting_on_principal_ms > 0 {
        parts.push(format!(
            "{} waiting on a principal",
            crate::text::duration(time.waiting_on_principal_ms)
        ));
    }
    if let Some(approval) = time.approval_to_merge_ms {
        parts.push(format!(
            "{} from approval to merge",
            crate::text::duration(approval)
        ));
    }
    parts.join(" · ")
}

/// `3 sessions · 2 submissions · 4 change requests · 2d to done`, then what the sessions used as
/// [`usage_stats`] says it.
pub fn item_stats(stats: &ItemStats) -> String {
    let mut parts = vec![
        count(stats.sessions, "session", "sessions"),
        count(stats.submissions, "submission", "submissions"),
        count(stats.change_requests, "change request", "change requests"),
    ];
    if let Some(lead) = stats.lead_ms {
        parts.push(format!("{} to done", crate::text::duration(lead)));
    }
    parts.extend(usage_stats(&stats.usage));
    parts.join(" · ")
}

fn count(count: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        crate::text::count(count as u64),
        if count == 1 { one } else { many }
    )
}

/// `1.2M tokens`, `$4.12 estimated, 2 turns unreported`, `1h02m in turns`, `120 tool calls, 7
/// failed` and `1 session not counted yet`: what is known of what sessions used, and what is not.
/// Nothing for sessions that were neither counted nor started.
pub fn usage_stats(usage: &UsageStats) -> Vec<String> {
    let mut parts = Vec::new();
    if usage.counted > 0 {
        parts.push(match usage.tokens.sum() {
            0 if usage.turns_without_tokens > 0 => "tokens not reported".to_string(),
            tokens => format!(
                "{} tokens{}",
                crate::text::tokens(tokens),
                unreported(usage.turns_without_tokens)
            ),
        });
        // Without a cost and without a turn that left it out, nothing was used to cost.
        if usage.cost.is_empty() && usage.turns_without_cost > 0 {
            parts.push("cost not reported".to_string());
        }
        for (currency, micros) in &usage.cost {
            parts.push(format!(
                "{} estimated{}",
                cost(*micros, currency),
                unreported(usage.turns_without_cost)
            ));
        }
        parts.push(format!(
            "{} in turns",
            crate::text::duration(usage.turn_time_ms)
        ));
        let mut tool_calls = match usage.tool_calls {
            1 => "1 tool call".to_string(),
            calls => format!("{} tool calls", crate::text::count(calls)),
        };
        if usage.failed_tool_calls > 0 {
            tool_calls.push_str(&format!(
                ", {} failed",
                crate::text::count(usage.failed_tool_calls)
            ));
        }
        parts.push(tool_calls);
    }
    if usage.uncounted > 0 {
        parts.push(format!(
            "{} not counted yet",
            count(usage.uncounted, "session", "sessions")
        ));
    }
    parts
}

fn cost(micros: u64, currency: &str) -> String {
    crate::text::cost(micros as f64 / 1_000_000.0, currency)
}

/// `, 2 turns unreported`, or nothing when every turn was.
fn unreported(turns: u64) -> String {
    match turns {
        0 => String::new(),
        1 => ", 1 turn unreported".to_string(),
        turns => format!(", {turns} turns unreported"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_say_what_the_sessions_used_and_what_is_not_known() {
        let mut usage = UsageStats {
            counted: 3,
            uncounted: 1,
            turns: 9,
            turns_without_cost: 2,
            turn_time_ms: 62 * 60_000,
            tool_calls: 120,
            failed_tool_calls: 7,
            ..UsageStats::default()
        };
        usage.tokens.output = 1_200_000;
        usage.cost.insert("USD".into(), 4_120_000);
        usage.cost.insert("EUR".into(), 500_000);
        let stats = ItemStats {
            sessions: 4,
            submissions: 2,
            change_requests: 2,
            lead_ms: Some(22 * 60_000),
            usage,
            ..ItemStats::default()
        };
        assert_eq!(
            item_stats(&stats),
            "4 sessions · 2 submissions · 2 change requests · 22m to done · 1.2M tokens \
             · 0.50 EUR estimated, 2 turns unreported · $4.12 estimated, 2 turns unreported \
             · 1h02m in turns · 120 tool calls, 7 failed · 1 session not counted yet"
        );
        let uncounted = ItemStats {
            sessions: 1,
            usage: UsageStats {
                uncounted: 1,
                ..UsageStats::default()
            },
            ..ItemStats::default()
        };
        assert_eq!(
            item_stats(&uncounted),
            "1 session · 0 submissions · 0 change requests · 1 session not counted yet"
        );
    }

    #[test]
    fn the_time_says_what_the_model_and_the_tools_took_and_what_is_not_known() {
        let minutes = |minutes: u64| minutes * 60_000;
        let usage = UsageStats {
            counted: 3,
            uncounted: 1,
            time: TimeStats {
                counted: 2,
                // The live session, and one counted before tool time was.
                uncounted: 2,
                turn_time_ms: minutes(130),
                tool_time_ms: minutes(105),
                by_kind: Default::default(),
                by_command: [
                    ("cargo test", 62),
                    ("cargo build", 18),
                    ("git", 6),
                    ("ls", 1),
                ]
                .into_iter()
                .map(|(command, time)| (command.to_string(), minutes(time)))
                .collect(),
            },
            ..UsageStats::default()
        };
        assert_eq!(
            turn_time(&usage).unwrap(),
            "time in turns 2h10m: model 25m · tools 1h45m (cargo test 1h02m, cargo build 18m, \
             git 6m, ...) · time not counted yet for 1 session"
        );
        let none = UsageStats {
            uncounted: 1,
            time: TimeStats {
                uncounted: 1,
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        assert_eq!(turn_time(&none), None, "the counts line names it");
        let parallel = UsageStats {
            counted: 1,
            time: TimeStats {
                counted: 1,
                turn_time_ms: minutes(20),
                tool_time_ms: minutes(10),
                by_command: [("cargo test", 10), ("cargo build", 8)]
                    .into_iter()
                    .map(|(command, time)| (command.to_string(), minutes(time)))
                    .collect(),
                ..TimeStats::default()
            },
            ..UsageStats::default()
        };
        assert_eq!(
            turn_time(&parallel).unwrap(),
            "time in turns 20m: model 10m · tools 10m (cargo test 10m, cargo build 8m; commands \
             at the same time count in each)"
        );

        let checks = CheckStats {
            at_submission: 2,
            at_merge: 1,
            ran_ms: minutes(12),
            waited_ms: minutes(1),
            by_check: [("clippy", 2), ("test", 10)]
                .into_iter()
                .map(|(name, time)| {
                    (
                        wf_core::name::CommandName::new(name).unwrap(),
                        minutes(time),
                    )
                })
                .collect(),
            skipped: 2,
        };
        assert_eq!(
            check_runs(&checks).unwrap(),
            "checks 3 runs in 12m (2 at submission, 1 at the merge): test 10m, clippy 2m \
             · 2 skipped, passed on the same tree · 1m waiting for the check worktree"
        );
        assert_eq!(check_runs(&CheckStats::default()), None);

        let time = ItemTime {
            before_sessions_ms: minutes(120),
            in_sessions_ms: minutes(180),
            waiting_on_principal_ms: minutes(60),
            approval_to_merge_ms: Some(minutes(20)),
        };
        assert_eq!(
            item_time(&time),
            "item 2h00m before its first session · 3h00m in sessions · 1h00m waiting on a \
             principal · 20m from approval to merge"
        );
    }

    #[test]
    fn a_cost_is_not_reported_only_when_a_turn_left_it_out() {
        // Its agent failed before it answered the first prompt: nothing was used.
        let no_turn = UsageStats {
            counted: 1,
            ..UsageStats::default()
        };
        assert_eq!(
            usage_stats(&no_turn),
            ["0 tokens", "0.0s in turns", "0 tool calls"]
        );
        assert!(!cost_cell(&no_turn).contains("not reported"));
        let unreported = UsageStats {
            counted: 1,
            turns: 2,
            turns_without_cost: 2,
            ..UsageStats::default()
        };
        assert!(usage_stats(&unreported).contains(&"cost not reported".to_string()));
        assert_eq!(cost_cell(&unreported), "not reported");
    }
}
