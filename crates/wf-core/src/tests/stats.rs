use crate::event::Event;
use crate::id::{ItemId, SessionId};
use crate::identity::AgentId;
use crate::item::ItemState;
use crate::name::AgentName;
use crate::session::EndReason;
use crate::stats::{ItemStats, RECENT_MS, UsageStats};
use crate::testing::*;
use crate::usage::Usage;

fn item_id(event: &Event) -> ItemId {
    event.id().into()
}

fn session_id(event: &Event) -> SessionId {
    event.id().into()
}

const HOUR: u64 = 60 * 60 * 1000;

#[test]
fn stats_count_what_was_done_lately_and_how_attempts_ended() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let start = 10 * RECENT_MS;
    fixture.apply(&mut state, 0, start, define_agent("coder"));
    let old = item_id(&fixture.apply(&mut state, 0, start, create("task", "old")));
    let new = item_id(&fixture.apply(&mut state, 0, start, create("task", "new")));
    // `old` was done long ago.
    let first = session_id(&fixture.apply(&mut state, 0, start, start_session("coder", old)));
    fixture.apply(
        &mut state,
        0,
        start + HOUR,
        end_session(first, EndReason::Released),
    );
    fixture.apply(&mut state, 0, start + HOUR, moved(old, ItemState::Done));
    // `new` took a failed attempt and a cancelled one, then two hours of work to be done.
    let now = start + 2 * RECENT_MS;
    let failed =
        session_id(&fixture.apply(&mut state, 0, now - 5 * HOUR, start_session("coder", new)));
    fixture.apply(
        &mut state,
        0,
        now - 4 * HOUR,
        end_session(failed, EndReason::Failed),
    );
    let stopped =
        session_id(&fixture.apply(&mut state, 0, now - 4 * HOUR, start_session("coder", new)));
    fixture.apply(
        &mut state,
        0,
        now - 3 * HOUR,
        end_session(stopped, EndReason::Cancelled),
    );
    let done =
        session_id(&fixture.apply(&mut state, 0, now - 3 * HOUR, start_session("coder", new)));
    fixture.apply(
        &mut state,
        0,
        now - HOUR,
        end_session(done, EndReason::Submitted),
    );
    fixture.apply(&mut state, 0, now - HOUR, moved(new, ItemState::Done));
    let live = item_id(&fixture.apply(&mut state, 0, now, create("task", "live")));
    fixture.apply(&mut state, 0, now, start_session("coder", live));

    let project = state.project_stats(now);
    assert_eq!(project.done_lately, 1);
    // From the first work session of `new` to its move to done.
    assert_eq!(project.median_lead_ms, Some(4 * HOUR));
    // The released, the failed and the submitted session; not the cancelled one.
    assert_eq!((project.failed_attempts, project.attempts), (2, 3));

    let coder = AgentId {
        principal: fixture.founder.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let agent = state.agent_stats(&coder);
    assert_eq!(agent.sessions, 5);
    assert_eq!(agent.live, 1);
    assert_eq!((agent.finished, agent.failed), (1, 2));
    // One, one, one and two hours.
    assert_eq!(agent.median_duration_ms, Some(HOUR));
}

#[test]
fn item_stats_count_rounds_and_the_time_to_done() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, HOUR, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("task", "work")));
    let first = session_id(&fixture.apply(&mut state, 0, 2 * HOUR, start_session("coder", item)));
    fixture.apply(
        &mut state,
        0,
        3 * HOUR,
        end_session(first, EndReason::Submitted),
    );
    fixture.apply(&mut state, 0, 3 * HOUR, change_request(item, "add a test"));
    fixture.apply(&mut state, 0, 3 * HOUR, change_request(item, "and docs"));
    let second = session_id(&fixture.apply(&mut state, 0, 4 * HOUR, start_session("coder", item)));
    fixture.apply(
        &mut state,
        0,
        5 * HOUR,
        end_session(second, EndReason::Submitted),
    );
    assert_eq!(
        state.item_stats(item),
        Some(ItemStats {
            sessions: 2,
            submissions: 2,
            change_requests: 2,
            lead_ms: None,
            usage: UsageStats {
                uncounted: 2,
                ..UsageStats::default()
            },
        })
    );
    fixture.apply(&mut state, 0, 6 * HOUR, moved(item, ItemState::Done));
    fixture.apply(&mut state, 0, 7 * HOUR, archive(item));
    // From the first session to done, and still for the archived item.
    assert_eq!(state.item_stats(item).unwrap().lead_ms, Some(4 * HOUR));
}

#[test]
fn check_failures_count_as_change_requests() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("task", "work")));
    fixture.apply(&mut state, 0, 2 * HOUR, change_request(item, "rename"));
    fixture.apply(&mut state, 0, 2 * HOUR, check_failure(item, "cargo test"));
    assert_eq!(state.item_stats(item).unwrap().change_requests, 2);
}

/// What a session used: `turns` turns of `output` output tokens, of which `without_cost` reported
/// no cost, costing `micros` dollars in millionths for the rest.
fn costing(turns: u32, output: u64, micros: u64, without_cost: u32) -> Usage {
    let mut usage = usage(turns, output);
    usage.cost.insert("USD".into(), micros);
    usage.turns_without_cost = without_cost;
    usage.turn_time_ms = u64::from(turns) * 60_000;
    usage.tool_calls = 2 * turns;
    usage.failed_tool_calls = 1;
    usage
}

#[test]
fn usage_sums_the_counts_of_every_session_of_any_device_and_leaves_out_what_is_unknown() {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    let now = 10 * RECENT_MS;
    fixture.apply(&mut state, 0, now - 9 * HOUR, define_agent("coder"));
    fixture.apply(&mut state, 0, now - 9 * HOUR, define_agent("reviewer"));
    // `whole` is done with a work session on the first device and a review on the second, both
    // counted with every turn's cost.
    let whole = item_id(&fixture.apply(&mut state, 0, now - 8 * HOUR, create("task", "whole")));
    let work =
        session_id(&fixture.apply(&mut state, 0, now - 8 * HOUR, start_session("coder", whole)));
    fixture.apply(
        &mut state,
        0,
        now - 7 * HOUR,
        end_session(work, EndReason::Submitted),
    );
    fixture.apply(
        &mut state,
        0,
        now - 7 * HOUR,
        count_usage(work, costing(3, 300, 2_000_000, 0)),
    );
    let review = session_id(&fixture.apply(
        &mut state,
        1,
        now - 7 * HOUR,
        start_review("reviewer", whole, None),
    ));
    fixture.apply(
        &mut state,
        1,
        now - 6 * HOUR,
        end_session(review, EndReason::Reviewed),
    );
    fixture.apply(
        &mut state,
        1,
        now - 6 * HOUR,
        count_usage(review, costing(1, 100, 1_000_000, 0)),
    );
    fixture.apply(&mut state, 0, now - 6 * HOUR, moved(whole, ItemState::Done));
    // `partial` is done with a session whose harness left the cost of a turn out.
    let partial = item_id(&fixture.apply(&mut state, 0, now - 5 * HOUR, create("task", "partial")));
    let unreported = session_id(&fixture.apply(
        &mut state,
        1,
        now - 5 * HOUR,
        start_session("coder", partial),
    ));
    fixture.apply(
        &mut state,
        1,
        now - 4 * HOUR,
        end_session(unreported, EndReason::Submitted),
    );
    fixture.apply(
        &mut state,
        1,
        now - 4 * HOUR,
        count_usage(unreported, costing(9, 900, 4_120_000, 2)),
    );
    fixture.apply(
        &mut state,
        0,
        now - 4 * HOUR,
        moved(partial, ItemState::Done),
    );
    // `live` has a session not counted yet.
    let live = item_id(&fixture.apply(&mut state, 0, now - HOUR, create("task", "live")));
    fixture.apply(&mut state, 0, now - HOUR, start_session("coder", live));

    let usage = state.item_stats(whole).unwrap().usage;
    assert_eq!((usage.counted, usage.uncounted), (2, 0));
    assert_eq!(usage.tokens.output, 400);
    assert_eq!(usage.cost.get("USD"), Some(&3_000_000));
    assert_eq!((usage.turns, usage.turns_without_cost), (4, 0));
    assert_eq!(usage.turn_time_ms, 4 * 60_000);
    assert_eq!((usage.tool_calls, usage.failed_tool_calls), (8, 2));
    assert_eq!(usage.whole_cost(), Some(("USD", 3_000_000)));
    let usage = state.item_stats(partial).unwrap().usage;
    assert_eq!((usage.turns, usage.turns_without_cost), (9, 2));
    assert_eq!(usage.whole_cost(), None);
    let usage = state.item_stats(live).unwrap().usage;
    assert_eq!((usage.counted, usage.uncounted), (0, 1));

    let coder = AgentId {
        principal: fixture.founder.key(),
        name: AgentName::new("coder").unwrap(),
    };
    let usage = state.agent_stats(&coder).usage;
    assert_eq!((usage.counted, usage.uncounted), (2, 1));
    assert_eq!(usage.cost.get("USD"), Some(&6_120_000));

    let project = state.project_stats(now);
    assert_eq!((project.usage.counted, project.usage.uncounted), (3, 1));
    assert_eq!(project.usage.cost.get("USD"), Some(&7_120_000));
    assert_eq!(project.usage.turns_without_cost, 2);
    // Only `whole` has its whole cost known.
    assert_eq!(project.median_done_cost.get("USD"), Some(&3_000_000));
    assert_eq!(project.done_cost_unknown, 1);
}

#[test]
fn a_done_item_whose_sessions_had_no_turn_has_no_cost_to_know() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let now = 10 * RECENT_MS;
    fixture.apply(&mut state, 0, now - 2 * HOUR, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, now - 2 * HOUR, create("task", "work")));
    let session = session_id(&fixture.apply(
        &mut state,
        0,
        now - 2 * HOUR,
        start_session("coder", item),
    ));
    fixture.apply(
        &mut state,
        0,
        now - HOUR,
        end_session(session, EndReason::Failed),
    );
    // Its agent failed before it answered the first prompt.
    fixture.apply(&mut state, 0, now - HOUR, count_usage(session, usage(0, 0)));
    fixture.apply(&mut state, 0, now - HOUR, moved(item, ItemState::Done));

    let usage = state.item_stats(item).unwrap().usage;
    assert_eq!((usage.counted, usage.turns), (1, 0));
    assert!(usage.cost.is_empty());
    let project = state.project_stats(now);
    assert_eq!(project.done_lately, 1);
    assert!(project.median_done_cost.is_empty());
    assert_eq!(project.done_cost_unknown, 0);
}

#[test]
fn costs_in_different_currencies_are_not_added_up() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, HOUR, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("task", "work")));
    for currency in ["USD", "EUR"] {
        let session = session_id(&fixture.apply(&mut state, 0, HOUR, start_session("coder", item)));
        fixture.apply(
            &mut state,
            0,
            HOUR,
            end_session(session, EndReason::Released),
        );
        let mut counted = usage(1, 10);
        counted.cost.insert(currency.into(), 1_000_000);
        fixture.apply(&mut state, 0, HOUR, count_usage(session, counted));
    }
    let usage = state.item_stats(item).unwrap().usage;
    assert_eq!(usage.cost.len(), 2);
    assert_eq!(usage.cost.get("EUR"), Some(&1_000_000));
    assert_eq!(usage.whole_cost(), None);
}
