use serde_json::{Value, json};
use wf_core::usage::{ModelTokens, ToolKind, ToolTime};

use super::*;

/// Lines of a real Claude session that wf resumed after a restart: two connections, a turn each.
/// The prompts are cut short and the tool calls left without their content; the failed call is
/// from another real session, put into the first turn.
const CLAUDE_RESUMED: &str = include_str!("claude_resumed.jsonl");

/// Lines of one turn of a real Claude session that read files, ran a test and submitted. The
/// prompt, the output and long commands are cut short, and what is not a tool call, a cost or a
/// response is left out.
const CLAUDE_TOOL_CALLS: &str = include_str!("claude_tool_calls.jsonl");

fn entries(lines: &str) -> Vec<TranscriptEntry> {
    lines
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn entry(millis: i64, direction: Direction, message: Value) -> TranscriptEntry {
    TranscriptEntry {
        at: Timestamp::from_millisecond(millis).unwrap(),
        direction,
        message,
    }
}

fn initialize(millis: i64, agent: &str) -> [TranscriptEntry; 2] {
    [
        entry(
            millis,
            Direction::ToAgent,
            json!({"id": "init", "method": "initialize", "params": {}}),
        ),
        entry(
            millis,
            Direction::FromAgent,
            json!({"id": "init", "result": {"agentInfo": {"name": agent}}}),
        ),
    ]
}

fn prompt(millis: i64, id: &str) -> TranscriptEntry {
    entry(
        millis,
        Direction::ToAgent,
        json!({"id": id, "method": "session/prompt", "params": {"prompt": []}}),
    )
}

fn response(millis: i64, id: &str, result: Value) -> TranscriptEntry {
    entry(
        millis,
        Direction::FromAgent,
        json!({"id": id, "result": result}),
    )
}

fn update(millis: i64, update: Value) -> TranscriptEntry {
    entry(
        millis,
        Direction::FromAgent,
        json!({"method": "session/update", "params": {"update": update}}),
    )
}

fn tokens(input: u64, output: u64, cache_read: u64, cache_write: u64) -> Tokens {
    Tokens {
        input,
        output,
        thought: 0,
        cache_read,
        cache_write,
    }
}

#[test]
fn a_resumed_claude_session_sums_its_turns_and_the_cost_of_each_connection() {
    let usage = count(&entries(CLAUDE_RESUMED)).usage;
    assert_eq!(
        usage,
        Usage {
            counting: COUNTING,
            // `_meta.quota.model_usage` has the haiku tokens that `usage` leaves out.
            tokens: vec![
                ModelTokens {
                    model: Some("claude-haiku-5-5".into()),
                    tokens: tokens(2_263, 23, 0, 0),
                },
                ModelTokens {
                    model: Some("claude-opus-5-5".into()),
                    tokens: tokens(
                        142 + 36,
                        34_717 + 7_557,
                        7_150_311 + 2_922_301,
                        141_627 + 21_188
                    ),
                },
            ],
            // 3.258224 before the restart, then 0.905248 from zero again.
            cost: BTreeMap::from([("USD".into(), 3_258_224 + 905_248)]),
            turns: 2,
            turns_without_tokens: 0,
            turns_without_cost: 0,
            // 16:53:00.362 to 17:04:47.645, then 17:04:48.838 to 17:09:16.052, and not the second
            // between them, while wf restarted.
            turn_time_ms: 707_283 + 267_214,
            tool_calls: 5,
            failed_tool_calls: 1,
        }
    );
}

#[test]
fn gemini_tokens_come_from_the_quota_without_a_model() {
    // As Gemini sends them: only in `_meta.quota.token_count`, and no cost.
    let mut lines = initialize(0, "gemini-cli").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(response(
        3_000,
        "1",
        json!({"stopReason": "end_turn", "_meta": {"quota": {"token_count": {
            "inputTokens": 1_200, "outputTokens": 300, "cachedInputTokens": 800,
            "reasoningOutputTokens": 50, "totalTokens": 1_550,
        }}}}),
    ));
    let usage = count(&lines).usage;
    assert_eq!(
        usage.tokens,
        vec![ModelTokens {
            model: None,
            tokens: Tokens {
                input: 1_200,
                output: 300,
                thought: 50,
                cache_read: 800,
                cache_write: 0,
            },
        }]
    );
    assert_eq!((usage.turns, usage.turns_without_tokens), (1, 0));
    assert_eq!(usage.turns_without_cost, 1);
    assert!(usage.cost.is_empty());
    assert_eq!(usage.turn_time_ms, 2_000);
}

#[test]
fn opencode_tokens_count_as_not_reported() {
    let mut lines = initialize(0, "OpenCode").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(response(
        2_000,
        "1",
        json!({"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15}}),
    ));
    let usage = count(&lines).usage;
    assert!(usage.tokens.is_empty());
    assert_eq!((usage.turns, usage.turns_without_tokens), (1, 1));
}

#[test]
fn a_turn_without_a_response_ends_with_its_connection_and_reports_nothing() {
    // The daemon stopped during the first turn; the session was resumed in a new connection.
    let mut lines = initialize(0, "claude").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(update(
        4_000,
        json!({"sessionUpdate": "tool_call", "toolCallId": "a", "status": "pending"}),
    ));
    lines.extend(initialize(60_000, "claude"));
    lines.push(prompt(61_000, "2"));
    lines.push(update(
        61_500,
        json!({"sessionUpdate": "usage_update", "used": 1, "size": 10, "cost": {"amount": 0.5, "currency": "USD"}}),
    ));
    lines.push(response(
        62_000,
        "2",
        json!({"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 5}}),
    ));
    let usage = count(&lines).usage;
    assert_eq!(usage.turns, 2);
    assert_eq!(usage.turns_without_tokens, 1);
    assert_eq!(usage.turns_without_cost, 1);
    assert_eq!(usage.turn_time_ms, 3_000 + 1_000);
    assert_eq!(usage.tool_calls, 1);
    assert_eq!(usage.cost, BTreeMap::from([("USD".into(), 500_000)]));
    // Tokens from `usage` alone do not say the model.
    assert_eq!(usage.tokens[0].model, None);
}

#[test]
fn an_error_ends_its_turn_without_tokens_and_a_denied_call_failed() {
    let mut lines = initialize(0, "claude").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(update(
        1_100,
        json!({"sessionUpdate": "tool_call", "toolCallId": "a", "status": "pending"}),
    ));
    lines.push(entry(
        1_200,
        Direction::Wf,
        json!({"toolCallId": "a", "decision": {"permission": "deny", "by": {"kind": "principal"}, "reason": null}}),
    ));
    lines.push(entry(
        1_500,
        Direction::FromAgent,
        json!({"id": "1", "error": {"code": -32603, "message": "overloaded"}}),
    ));
    let usage = count(&lines).usage;
    assert_eq!(
        (usage.turns, usage.turns_without_tokens, usage.turn_time_ms),
        (1, 1, 500)
    );
    assert_eq!((usage.tool_calls, usage.failed_tool_calls), (1, 1));
}

#[test]
fn a_usage_update_reads_the_context_and_the_cost() {
    let update = json!({"sessionUpdate": "usage_update", "used": 68620, "size": 1000000, "cost": {"amount": 0.0014, "currency": "USD"}});
    assert_eq!(
        UsageUpdate::parse(&update),
        Some(UsageUpdate {
            used: 68620,
            size: 1000000,
            cost: Some(Cost {
                amount: 0.0014,
                currency: "USD".into(),
            }),
        })
    );
    assert_eq!(
        UsageUpdate::parse(&json!({"sessionUpdate": "plan", "used": 1, "size": 2})),
        None
    );
}

#[test]
fn a_turn_of_claude_splits_into_its_tool_calls_by_kind_and_command() {
    let counted = count(&entries(CLAUDE_TOOL_CALLS));
    // 12:33:12.833 to 12:34:40.573.
    assert_eq!(counted.usage.turn_time_ms, 87_740);
    assert_eq!(counted.usage.tool_calls, 12);
    assert_eq!(
        counted.tool_time,
        ToolTime {
            counting: COUNTING,
            // Each call from the update that brought its input to the one that says it
            // completed: the second and a half before, while the model wrote the input, is the
            // model's.
            total_ms: 13_325,
            by_kind: BTreeMap::from([(ToolKind::Read, 1_805), (ToolKind::Execute, 11_519)]),
            by_command: BTreeMap::from([
                // `cargo clippy -p wf-cli --tests 2>&1 | tail -3 && git commit -qam "..."`
                ("cargo clippy && git".into(), 1_247),
                // `cd /repo && cargo fmt -p wf-cli && cargo test -p wf-cli --test sessions ...`
                ("cargo fmt && cargo test".into(), 9_075),
                ("grep".into(), 487),
                ("python3".into(), 70),
                ("sed".into(), 47),
                ("sed; grep".into(), 39),
                ("wf comment && wf work submit".into(), 552),
            ]),
        }
    );
}

fn tool_call(millis: i64, id: &str, kind: &str, command: Option<&str>) -> TranscriptEntry {
    let mut call =
        json!({"sessionUpdate": "tool_call", "toolCallId": id, "status": "pending", "kind": kind});
    if let Some(command) = command {
        call["rawInput"] = json!({"command": command});
    }
    update(millis, call)
}

fn call_ended(millis: i64, id: &str, status: &str) -> TranscriptEntry {
    update(
        millis,
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status}),
    )
}

#[test]
fn calls_at_the_same_time_count_once_and_one_without_an_end_ends_with_its_turn() {
    let mut lines = initialize(0, "claude").to_vec();
    lines.push(prompt(1_000, "1"));
    // Two tests at once, from 2 s to 10 s, and a search from 4 s to 6 s within them.
    lines.push(tool_call(
        2_000,
        "a",
        "execute",
        Some("cargo test -p wf-core"),
    ));
    lines.push(tool_call(
        3_000,
        "b",
        "execute",
        Some("cd x && cargo test -p wf-cli"),
    ));
    lines.push(tool_call(4_000, "c", "search", None));
    lines.push(call_ended(6_000, "c", "completed"));
    lines.push(call_ended(9_000, "a", "completed"));
    lines.push(call_ended(10_000, "b", "failed"));
    // A build that never says it ended: the turn ends at 15 s.
    lines.push(tool_call(12_000, "d", "execute", Some("cargo build")));
    lines.push(response(15_000, "1", json!({"stopReason": "end_turn"})));
    // Updates after the turn add nothing to it.
    lines.push(call_ended(20_000, "d", "completed"));
    let counted = count(&lines);
    assert_eq!(counted.usage.turn_time_ms, 14_000);
    assert_eq!(
        counted.tool_time,
        ToolTime {
            counting: COUNTING,
            total_ms: 8_000 + 3_000,
            by_kind: BTreeMap::from([
                (ToolKind::Search, 2_000),
                (ToolKind::Execute, 8_000 + 3_000),
            ]),
            by_command: BTreeMap::from([
                ("cargo test".into(), 8_000),
                ("cargo build".into(), 3_000),
            ]),
        }
    );
}

#[test]
fn a_call_in_a_turn_that_ended_without_a_response_ends_with_the_connection() {
    // The daemon stopped during a test; the session was resumed in a new connection.
    let mut lines = initialize(0, "claude").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(tool_call(2_000, "a", "execute", Some("cargo test")));
    lines.push(update(
        5_000,
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "..."}}),
    ));
    lines.extend(initialize(60_000, "claude"));
    let counted = count(&lines);
    assert_eq!(counted.usage.turn_time_ms, 4_000);
    assert_eq!(counted.tool_time.total_ms, 3_000);
    assert_eq!(
        counted.tool_time.by_command,
        BTreeMap::from([("cargo test".into(), 3_000)])
    );
}
