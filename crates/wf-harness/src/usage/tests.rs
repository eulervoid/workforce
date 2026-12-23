use serde_json::{Value, json};
use wf_core::usage::{ModelTokens, ToolKind, ToolTime};

use super::*;
use crate::Protocol;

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
fn a_turn_left_open_does_not_last_until_the_snapshot_the_next_daemon_took() {
    let mut lines = initialize(0, "claude").to_vec();
    lines.push(prompt(1_000, "1"));
    lines.push(update(
        1_100,
        json!({"sessionUpdate": "tool_call", "toolCallId": "a", "status": "pending"}),
    ));
    lines.push(update(
        1_500,
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hm"}}),
    ));
    lines.push(entry(
        9_000_000,
        Direction::Wf,
        json!({"snapshot": "0".repeat(40), "at": "turn_end", "left_out": []}),
    ));
    let counted = count(&lines);
    assert_eq!(counted.usage.turn_time_ms, 500);
    assert_eq!(counted.tool_time.total_ms, 400);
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

/// The lines of one script in `protocol`: two connections, the second resumed, with tool calls of
/// the session and of a subagent's, a cost and tokens in each, a turn that fails and one whose
/// prompt is refused. v2 adds what only v2 sends: a subagent's own `idle`, the `idle` of a resumed
/// session and a repeated one, each with tokens that must not count again.
fn script(protocol: Protocol) -> Vec<TranscriptEntry> {
    const SESSION: &str = "session";
    const CHILD: &str = "session-child";
    let v2 = protocol == Protocol::V2;
    let answer = |millis: i64, id: i64, result: Value| {
        entry(
            millis,
            Direction::FromAgent,
            json!({"id": id, "result": result}),
        )
    };
    let initialize = |millis: i64| {
        let result = match protocol {
            Protocol::V1 => json!({"protocolVersion": 1, "agentInfo": {"name": "claude"}}),
            Protocol::V2 => json!({"protocolVersion": 2, "info": {"name": "claude"}}),
        };
        [
            entry(
                millis,
                Direction::ToAgent,
                json!({"id": 0, "method": "initialize", "params": {"protocolVersion": 2}}),
            ),
            answer(millis, 0, result),
        ]
    };
    let prompt = |millis: i64, id: i64| {
        entry(
            millis,
            Direction::ToAgent,
            json!({"id": id, "method": "session/prompt", "params": {"sessionId": SESSION, "prompt": []}}),
        )
    };
    let notify = |millis: i64, session: &str, update: Value| {
        entry(
            millis,
            Direction::FromAgent,
            json!({"method": "session/update", "params": {"sessionId": session, "update": update}}),
        )
    };
    // In v1 a subagent's updates come in the parent's session.
    let child = if v2 { CHILD } else { SESSION };
    let call = |millis: i64, session: &str, id: &str, extra: Value| {
        let mut update = json!({
            "sessionUpdate": if v2 { "tool_call_update" } else { "tool_call" },
            "toolCallId": id,
            "status": "pending",
        });
        update
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        notify(millis, session, update)
    };
    let ended = |millis: i64, session: &str, id: &str, status: &str| {
        notify(
            millis,
            session,
            json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status}),
        )
    };
    let cost = |millis: i64, amount: f64| {
        notify(
            millis,
            SESSION,
            json!({"sessionUpdate": "usage_update", "used": 1, "size": 10, "cost": {"amount": amount, "currency": "USD"}}),
        )
    };
    let idle = |millis: i64, session: &str, end: Value| {
        let mut update = json!({"sessionUpdate": "state_update", "state": "idle"});
        update
            .as_object_mut()
            .unwrap()
            .extend(end.as_object().unwrap().clone());
        notify(millis, session, update)
    };
    // The end of turn `id`: its response in v1, its `idle` in v2 after the response accepted it.
    let mut lines = Vec::new();
    let end = |lines: &mut Vec<TranscriptEntry>, millis: i64, id: i64, result: Value| {
        if v2 {
            let accepted = json!({"messageId": format!("message-{id}")});
            lines.push(answer(millis - 900, id, accepted));
            lines.push(idle(millis, SESSION, result));
        } else {
            lines.push(answer(millis, id, result));
        }
    };
    let model_usage = json!({"stopReason": "end_turn", "_meta": {"quota": {"model_usage": [
        {"model": "opus", "token_count": {"inputTokens": 100, "outputTokens": 20, "cachedInputTokens": 5_000}},
        {"model": "haiku", "token_count": {"inputTokens": 30, "outputTokens": 3}},
    ]}}});
    let usage = json!({"stopReason": "end_turn", "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15}});

    lines.extend(initialize(0));
    lines.push(prompt(1_000, 1));
    lines.push(call(
        1_500,
        SESSION,
        "a",
        json!({"kind": "execute", "rawInput": {}}),
    ));
    lines.push(call(
        2_000,
        SESSION,
        "a",
        json!({"rawInput": {"command": "cargo test -p wf-core"}}),
    ));
    lines.push(call(
        3_000,
        SESSION,
        "b",
        json!({"kind": "search", "rawInput": {"pattern": "x"}}),
    ));
    if v2 {
        lines.push(notify(
            3_500,
            SESSION,
            json!({"sessionUpdate": "subagent_update", "sessionId": CHILD}),
        ));
        lines.push(notify(
            3_600,
            CHILD,
            json!({"sessionUpdate": "state_update", "state": "running"}),
        ));
    }
    lines.push(call(
        4_000,
        child,
        "c",
        json!({"kind": "read", "rawInput": {"path": "a.rs"}}),
    ));
    lines.push(ended(5_000, child, "c", "completed"));
    if v2 {
        lines.push(idle(5_500, CHILD, usage.clone()));
    }
    lines.push(ended(6_000, SESSION, "a", "completed"));
    lines.push(ended(7_000, SESSION, "b", "failed"));
    lines.push(cost(7_500, 0.5));
    end(&mut lines, 8_000, 1, model_usage.clone());
    if v2 {
        lines.push(idle(8_100, SESSION, model_usage.clone()));
    }

    lines.extend(initialize(60_000));
    if v2 {
        lines.push(idle(60_100, SESSION, model_usage));
    }
    lines.push(prompt(61_000, 2));
    lines.push(call(
        61_200,
        SESSION,
        "d",
        json!({"kind": "execute", "rawInput": {"command": "cargo build"}}),
    ));
    lines.push(cost(61_500, 0.25));
    end(&mut lines, 62_000, 2, usage);

    lines.push(prompt(64_000, 3));
    let failed = json!({"code": -32603, "message": "overloaded"});
    if v2 {
        lines.push(answer(64_100, 3, json!({"messageId": "message-3"})));
        lines.push(idle(
            64_500,
            SESSION,
            json!({"stopReason": "error", "error": failed}),
        ));
    } else {
        lines.push(entry(
            64_500,
            Direction::FromAgent,
            json!({"id": 3, "error": failed}),
        ));
    }
    // A prompt the agent refuses: in either version the error ends the turn.
    lines.push(prompt(65_000, 4));
    lines.push(entry(
        65_100,
        Direction::FromAgent,
        json!({"id": 4, "error": failed}),
    ));
    lines
}

#[test]
fn a_v2_transcript_counts_as_the_v1_transcript_of_the_same_script() {
    let v1 = count(&script(Protocol::V1));
    let v2 = count(&script(Protocol::V2));
    assert_eq!(v2, v1);
    assert_eq!(
        v2.usage,
        Usage {
            counting: COUNTING,
            tokens: vec![
                ModelTokens {
                    model: Some("opus".into()),
                    tokens: tokens(100, 20, 5_000, 0),
                },
                ModelTokens {
                    model: Some("haiku".into()),
                    tokens: tokens(30, 3, 0, 0),
                },
                ModelTokens {
                    model: None,
                    tokens: tokens(10, 5, 0, 0),
                },
            ],
            cost: BTreeMap::from([("USD".into(), 500_000 + 250_000)]),
            turns: 4,
            turns_without_tokens: 2,
            turns_without_cost: 2,
            turn_time_ms: 7_000 + 1_000 + 500 + 100,
            tool_calls: 4,
            failed_tool_calls: 1,
        }
    );
    assert_eq!(
        v2.tool_time,
        ToolTime {
            counting: COUNTING,
            // `a` from its input at 2 s to 6 s, `b` 3 s to 7 s, the subagent's `c` 4 s to 5 s,
            // and `d` from 61.2 s to the end of its turn at 62 s.
            total_ms: 5_000 + 800,
            by_kind: BTreeMap::from([
                (ToolKind::Execute, 4_000 + 800),
                (ToolKind::Search, 4_000),
                (ToolKind::Read, 1_000),
            ]),
            by_command: BTreeMap::from(
                [("cargo test".into(), 4_000), ("cargo build".into(), 800),]
            ),
        }
    );
}

#[test]
fn a_v2_turn_the_agent_takes_up_by_itself_counts_but_no_state_of_a_subagent_or_a_resume() {
    let initialize = |millis: i64| {
        [
            entry(
                millis,
                Direction::ToAgent,
                json!({"id": 0, "method": "initialize", "params": {"protocolVersion": 2}}),
            ),
            entry(
                millis,
                Direction::FromAgent,
                json!({"id": 0, "result": {"protocolVersion": 2, "info": {"name": "claude"}}}),
            ),
        ]
    };
    let state = |millis: i64, session: &str, state: &str, input: u64| {
        let mut update = json!({"sessionUpdate": "state_update", "state": state});
        if state == "idle" {
            update["usage"] = json!({"inputTokens": input, "outputTokens": 1});
        }
        entry(
            millis,
            Direction::FromAgent,
            json!({"method": "session/update", "params": {"sessionId": session, "update": update}}),
        )
    };
    let mut lines = Vec::new();
    lines.extend(initialize(0));
    lines.push(entry(
        1_000,
        Direction::ToAgent,
        json!({"id": 1, "method": "session/prompt", "params": {"sessionId": "session", "prompt": []}}),
    ));
    lines.push(response(1_100, "1", json!({})));
    lines.push(state(1_100, "session", "running", 0));
    lines.push(state(2_000, "session", "idle", 100));
    // A subagent that runs on in the background neither starts nor ends a turn.
    lines.push(state(3_000, "session-child", "running", 0));
    lines.push(state(4_000, "session-child", "idle", 1_000));
    // Its end wakes the session, which takes up a turn by itself.
    lines.push(state(5_000, "session", "running", 0));
    lines.push(state(7_000, "session", "idle", 10));
    // A resumed session goes idle, with the tokens of its last turn again, and the next
    // connection's states count only from its first prompt.
    lines.extend(initialize(60_000));
    lines.push(state(60_100, "session", "running", 0));
    lines.push(state(60_200, "session", "idle", 10));
    let usage = count(&lines).usage;
    assert_eq!(usage.turns, 2);
    assert_eq!(usage.turns_without_tokens, 0);
    assert_eq!(usage.tokens.len(), 1);
    assert_eq!(usage.tokens[0].tokens.input, 110);
    assert_eq!(usage.turn_time_ms, 1_000 + 2_000);
}

#[test]
fn a_scrubbed_transcript_counts_the_same() {
    use std::sync::Arc;
    use wf_scrub::{KnownValue, Pattern, ScrubRules, Scrubber};

    let known = |value: &str| KnownValue {
        kind: "A_VARIABLE".to_string(),
        value: value.to_string(),
    };
    for transcript in [
        include_str!("claude_tool_calls.jsonl"),
        include_str!("claude_resumed.jsonl"),
    ] {
        let entries = entries(transcript);
        let models: Vec<KnownValue> = count(&entries)
            .usage
            .tokens
            .iter()
            .filter_map(|model| model.model.as_deref())
            .map(known)
            .collect();
        assert!(!models.is_empty());
        let mut scrubber = crate::scrub::EntryScrubber::new(Arc::new(Scrubber::new(ScrubRules {
            // The names of the models, and every path.
            known: models,
            patterns: vec![Pattern {
                kind: "path".to_string(),
                regex: "/[^ \";]+".parse().unwrap(),
            }],
            ..ScrubRules::default()
        })));
        let mut scrubbed: Vec<TranscriptEntry> = entries
            .iter()
            .flat_map(|entry| scrubber.take(entry.clone()))
            .map(|line| line.entry)
            .collect();
        scrubbed.extend(scrubber.release().into_iter().map(|line| line.entry));
        assert_ne!(scrubbed, entries);
        assert_eq!(count(&scrubbed), count(&entries));
    }
}
