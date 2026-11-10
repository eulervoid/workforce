//! What the work took and used: the counts line of an item, and `wf stats`.

use super::item::item_label;
use super::table::table;
use super::text::*;
use crate::theme;
use crate::view::*;
use wf_core::stats::{ItemStats, ProjectStats, UsageStats};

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
        "TOOL CALLS",
    ]);
    for view in views {
        let usage = &view.stats.usage;
        table.add_row([
            view.agent.clone(),
            sessions_cell(view.stats.sessions, usage),
            view.stats.finished.to_string(),
            view.stats.failed.to_string(),
            tokens_cell(usage),
            cost_cell(usage),
            turn_time_cell(usage),
            tool_calls_cell(usage),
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
            item_label(
                view.item.id,
                &view.item.item_type,
                view.item.state,
                None,
                suffix,
            ),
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

fn tool_calls_cell(usage: &UsageStats) -> String {
    not_counted(usage, || match usage.failed_tool_calls {
        0 => usage.tool_calls.to_string(),
        failed => format!("{}, {failed} failed", usage.tool_calls),
    })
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
    format!("{count} {}", if count == 1 { one } else { many })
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
            calls => format!("{calls} tool calls"),
        };
        if usage.failed_tool_calls > 0 {
            tool_calls.push_str(&format!(", {} failed", usage.failed_tool_calls));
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
