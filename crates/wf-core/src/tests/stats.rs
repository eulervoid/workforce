use crate::event::{Event, EventBody};
use crate::id::{SessionId, TaskId};
use crate::identity::AgentId;
use crate::item::TaskState;
use crate::name::AgentName;
use crate::session::EndReason;
use crate::stats::{RECENT_MS, TaskStats, UsageStats};
use crate::testing::*;
use crate::usage::Usage;

fn item_id(event: &Event) -> TaskId {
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
    let old = item_id(&fixture.apply(&mut state, 0, start, create("old")));
    let new = item_id(&fixture.apply(&mut state, 0, start, create("new")));
    // `old` was done long ago.
    let first = session_id(&fixture.apply(&mut state, 0, start, start_session("coder", old)));
    fixture.apply(
        &mut state,
        0,
        start + HOUR,
        end_session(first, EndReason::Released),
    );
    fixture.apply(&mut state, 0, start + HOUR, moved(old, TaskState::Done));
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
    fixture.apply(&mut state, 0, now - HOUR, moved(new, TaskState::Done));
    let live = item_id(&fixture.apply(&mut state, 0, now, create("live")));
    fixture.apply(&mut state, 0, now, start_session("coder", live));

    let project = state.project_stats(now);
    assert_eq!(project.done_lately, 1);
    // From the first work session of `new` to its move to done.
    assert_eq!(project.median_lead_ms, Some(4 * HOUR));
    // The released, the failed and the submitted session; not the cancelled one.
    assert_eq!((project.failed_attempts, project.attempts), (2, 3));
    // Without the released one, of long ago.
    let lately = (project.failed_attempts_lately, project.attempts_lately);
    assert_eq!(lately, (1, 2));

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
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("work")));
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
        state.task_stats(item, 0),
        Some(TaskStats {
            sessions: 2,
            submissions: 2,
            change_requests: 2,
            lead_ms: None,
            usage: UsageStats {
                uncounted: 2,
                time: crate::stats::TimeStats {
                    uncounted: 2,
                    ..Default::default()
                },
                ..UsageStats::default()
            },
            time: crate::stats::TaskTime {
                before_sessions_ms: HOUR,
                in_sessions_ms: 2 * HOUR,
                ..Default::default()
            },
            ..TaskStats::default()
        })
    );
    fixture.apply(&mut state, 0, 6 * HOUR, moved(item, TaskState::Done));
    fixture.apply(&mut state, 0, 7 * HOUR, archive(item));
    // From the first session to done, and still for the archived item.
    assert_eq!(state.task_stats(item, 0).unwrap().lead_ms, Some(4 * HOUR));
}

#[test]
fn items_done_lately_that_were_sent_back_count_once_whoever_sent_them_back() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let start = 10 * RECENT_MS;
    let now = start + 2 * RECENT_MS;
    let mut created = |title| item_id(&fixture.apply(&mut state, 0, start, create(title)));
    let [long_ago, reviewed, checked, unchanged, unfinished] = [
        "done long ago",
        "sent back by a reviewer",
        "sent back by a check",
        "never sent back",
        "sent back and not done",
    ]
    .map(&mut created);
    for body in [
        change_request(long_ago, "rename"),
        moved(long_ago, TaskState::Done),
    ] {
        fixture.apply(&mut state, 0, start, body);
    }
    for body in [
        change_request(reviewed, "rename"),
        change_request(reviewed, "and add a test"),
        check_failure(checked, "cargo test"),
        change_request(unfinished, "rename"),
        moved(reviewed, TaskState::Done),
        moved(checked, TaskState::Done),
        moved(unchanged, TaskState::Done),
    ] {
        fixture.apply(&mut state, 0, now - HOUR, body);
    }
    let project = state.project_stats(now);
    assert_eq!((project.sent_back_lately, project.done_lately), (2, 3));
}

#[test]
fn check_failures_count_as_change_requests() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("work")));
    fixture.apply(&mut state, 0, 2 * HOUR, change_request(item, "rename"));
    fixture.apply(&mut state, 0, 2 * HOUR, check_failure(item, "cargo test"));
    assert_eq!(state.task_stats(item, 0).unwrap().change_requests, 2);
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
    let whole = item_id(&fixture.apply(&mut state, 0, now - 8 * HOUR, create("whole")));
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
    fixture.apply(&mut state, 0, now - 6 * HOUR, moved(whole, TaskState::Done));
    // `partial` is done with a session whose harness left the cost of a turn out.
    let partial = item_id(&fixture.apply(&mut state, 0, now - 5 * HOUR, create("partial")));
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
        moved(partial, TaskState::Done),
    );
    // `live` has a session not counted yet.
    let live = item_id(&fixture.apply(&mut state, 0, now - HOUR, create("live")));
    fixture.apply(&mut state, 0, now - HOUR, start_session("coder", live));

    let usage = state.task_stats(whole, 0).unwrap().usage;
    assert_eq!((usage.counted, usage.uncounted), (2, 0));
    assert_eq!(usage.tokens.output, 400);
    assert_eq!(usage.cost.get("USD"), Some(&3_000_000));
    assert_eq!((usage.turns, usage.turns_without_cost), (4, 0));
    assert_eq!(usage.turn_time_ms, 4 * 60_000);
    assert_eq!((usage.tool_calls, usage.failed_tool_calls), (8, 2));
    assert_eq!(usage.whole_cost(), Some(("USD", 3_000_000)));
    let usage = state.task_stats(partial, 0).unwrap().usage;
    assert_eq!((usage.turns, usage.turns_without_cost), (9, 2));
    assert_eq!(usage.whole_cost(), None);
    let usage = state.task_stats(live, 0).unwrap().usage;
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
    let item = item_id(&fixture.apply(&mut state, 0, now - 2 * HOUR, create("work")));
    let session =
        session_id(&fixture.apply(&mut state, 0, now - 2 * HOUR, start_session("coder", item)));
    fixture.apply(
        &mut state,
        0,
        now - HOUR,
        end_session(session, EndReason::Failed),
    );
    // Its agent failed before it answered the first prompt.
    fixture.apply(&mut state, 0, now - HOUR, count_usage(session, usage(0, 0)));
    fixture.apply(&mut state, 0, now - HOUR, moved(item, TaskState::Done));

    let usage = state.task_stats(item, 0).unwrap().usage;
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
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create("work")));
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
    let usage = state.task_stats(item, 0).unwrap().usage;
    assert_eq!(usage.cost.len(), 2);
    assert_eq!(usage.cost.get("EUR"), Some(&1_000_000));
    assert_eq!(usage.whole_cost(), None);
}

fn commit(byte: u8) -> crate::session::CommitId {
    let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
    crate::session::CommitId::Git(text.parse().unwrap())
}

fn check(name: &str, outcome: crate::event::CheckOutcome) -> crate::event::CheckTime {
    crate::event::CheckTime {
        name: crate::name::CommandName::new(name).unwrap(),
        outcome,
    }
}

#[test]
fn an_items_time_splits_into_before_its_sessions_in_them_waiting_and_up_to_the_merge() {
    use crate::event::{CheckOutcome, CheckRun, CheckStage};
    use crate::session::Verdict;
    use crate::stats::{CheckStats, TaskTime};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 0, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, HOUR, create_reviewed("work", "manual")));
    let session = session_id(&fixture.apply(&mut state, 0, 3 * HOUR, start_session("coder", item)));
    // A blocker that waits on the principal for an hour, while the session runs.
    let blocked = fixture.apply(&mut state, 0, 4 * HOUR, blocker(item, "which one?"));
    fixture.apply(
        &mut state,
        0,
        5 * HOUR,
        resolving(item, "this one", &[blocked.id().into()]),
    );
    fixture.apply(&mut state, 0, 6 * HOUR, submit_session(session, commit(1)));
    fixture.apply(
        &mut state,
        0,
        6 * HOUR,
        EventBody::CheckRun(CheckRun {
            task: item,
            stage: CheckStage::Submission { session },
            waited_ms: 60_000,
            checks: vec![
                check("fmt", CheckOutcome::Skipped),
                check(
                    "test",
                    CheckOutcome::Failed {
                        ms: 600_000,
                        target_ms: Some(300_000),
                    },
                ),
            ],
        }),
    );
    // The principal reviews two hours after the submission; the merge comes an hour later.
    fixture.apply(
        &mut state,
        0,
        8 * HOUR,
        verdict(item, commit(1), Verdict::Approve),
    );
    fixture.apply(
        &mut state,
        0,
        9 * HOUR,
        EventBody::CheckRun(CheckRun {
            task: item,
            stage: CheckStage::Merge,
            waited_ms: 0,
            checks: vec![check("test", CheckOutcome::Passed { ms: 120_000 })],
        }),
    );
    fixture.apply(&mut state, 0, 9 * HOUR, merged(item, commit(1), commit(2)));
    fixture.apply(&mut state, 0, 9 * HOUR, moved(item, TaskState::Done));

    let stats = state.task_stats(item, 30 * HOUR).unwrap();
    assert_eq!(
        stats.time,
        TaskTime {
            before_sessions_ms: 2 * HOUR,
            in_sessions_ms: 3 * HOUR,
            waiting_on_principal_ms: HOUR + 2 * HOUR,
            approval_to_merge_ms: Some(HOUR),
        },
        "up to done, not to now"
    );
    assert_eq!(
        stats.checks,
        CheckStats {
            at_submission: 1,
            at_merge: 1,
            ran_ms: 600_000 + 300_000 + 120_000,
            waited_ms: 60_000,
            by_check: [(
                crate::name::CommandName::new("test").unwrap(),
                600_000 + 300_000 + 120_000
            )]
            .into(),
            skipped: 1,
        }
    );
}

#[test]
fn a_review_that_waits_for_the_principal_counts_up_to_now() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 0, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, 0, create_reviewed("work", "manual")));
    let session = session_id(&fixture.apply(&mut state, 0, HOUR, start_session("coder", item)));
    fixture.apply(&mut state, 0, 2 * HOUR, submit_session(session, commit(1)));
    fixture.apply(&mut state, 0, 2 * HOUR, moved(item, TaskState::Review));
    let time = state.task_stats(item, 5 * HOUR).unwrap().time;
    assert_eq!(time.waiting_on_principal_ms, 3 * HOUR);
    assert_eq!(time.approval_to_merge_ms, None);
}

#[test]
fn the_time_of_sessions_sums_those_whose_count_splits_it() {
    use crate::usage::{ToolKind, ToolTime};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 0, define_agent("coder"));
    let item = item_id(&fixture.apply(&mut state, 0, 0, create("work")));
    let timed = session_id(&fixture.apply(&mut state, 0, HOUR, start_session("coder", item)));
    let older = session_id(&fixture.apply(&mut state, 0, HOUR, start_session("coder", item)));
    for session in [timed, older] {
        fixture.apply(
            &mut state,
            0,
            2 * HOUR,
            end_session(session, EndReason::Released),
        );
        let mut counted = usage(3, 10);
        counted.turn_time_ms = HOUR;
        counted.counting = 2;
        fixture.apply(&mut state, 0, 2 * HOUR, count_usage(session, counted));
    }
    // `older` was counted again for its usage, by the newer counting, but not yet for its time.
    let tool_time = ToolTime {
        counting: 2,
        total_ms: 40 * 60_000,
        by_kind: [(ToolKind::Execute, 40 * 60_000), (ToolKind::Read, 60_000)].into(),
        by_command: [("cargo test".to_string(), 30 * 60_000)].into(),
    };
    fixture.apply(
        &mut state,
        0,
        2 * HOUR,
        count_time(timed, tool_time.clone()),
    );
    fixture.apply(
        &mut state,
        0,
        2 * HOUR,
        count_time(
            older,
            ToolTime {
                counting: 1,
                ..tool_time.clone()
            },
        ),
    );
    let time = state.task_stats(item, 3 * HOUR).unwrap().usage.time;
    assert_eq!((time.counted, time.uncounted), (1, 1));
    assert_eq!(
        time.turn_time_ms, HOUR,
        "the turns of the timed session only"
    );
    assert_eq!(time.tool_time_ms, 40 * 60_000);
    assert_eq!(time.model_time_ms(), 20 * 60_000);
    assert_eq!(time.by_kind, tool_time.by_kind);
    assert_eq!(time.by_command, tool_time.by_command);
}

#[test]
fn a_blocker_resolved_after_the_task_was_cancelled_waited_until_it_was_cancelled() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let item = item_id(&fixture.apply(&mut state, 0, 0, create("work")));
    let question = fixture.apply(&mut state, 0, HOUR, blocker(item, "which crate?"));
    fixture.apply(&mut state, 0, 2 * HOUR, moved(item, TaskState::Cancelled));
    fixture.apply(
        &mut state,
        0,
        5 * HOUR,
        resolving(item, "", &[question.id().into()]),
    );
    let time = state.task_stats(item, 9 * HOUR).unwrap().time;
    assert_eq!(time.waiting_on_principal_ms, HOUR);
}
