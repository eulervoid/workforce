//! Pins the shape of every `--json` view. A deliberate change means bumping `SCHEMA_VERSION`
//! and reviewing the snapshot diff.

use std::collections::HashMap;

use wf_cli::view::{
    self, BlameView, BlamedCommitView, BlamedSessionView, BlamedTaskView, Envelope, LineCommitView,
    NotFoundView, OriginView, PassageView, ReportKind, ReportView, SaidKind, SaidView, WhyNotFound,
};
use wf_core::event::{Change, Event, EventBody, Reviewed, SessionEnded};
use wf_core::id::{BundleId, EventId, HashId, SessionId, TaskId};
use wf_core::identity::{DeviceKey, PrincipalKey};
use wf_core::item::{Priority, TaskEntry};
use wf_core::session::{ChangedFile, CommitId, EndReason, FileChange, Verdict};
use wf_core::state::State;
use wf_core::testing::*;

struct Scenario {
    device: DeviceKey,
    state: State,
    /// The founder, whose inbox is shown.
    principal: PrincipalKey,
    events: HashMap<EventId, Event>,
    task: TaskId,
    dependency: TaskId,
    done: TaskId,
    bundle: BundleId,
}

fn scenario() -> Scenario {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = HashMap::from([(fixture.genesis.id(), fixture.genesis.clone())]);
    let mut now = 2_000;
    let mut apply = |state: &mut State, body| {
        now += 1_000;
        let event = fixture.apply(state, 0, now, body);
        events.insert(event.id(), event.clone());
        event
    };

    apply(&mut state, define_agent("coder"));
    let dependency: TaskId = apply(&mut state, create("Pick a hash for event ids"))
        .id()
        .into();
    let task: TaskId = apply(
        &mut state,
        create_with_body(
            "Implement feed sync",
            &format!("blocked on #{}, ask @coder", dependency.short()),
        ),
    )
    .id()
    .into();
    let done: TaskId = apply(&mut state, create("Write spec")).id().into();
    apply(&mut state, edit(task, Change::Priority(Some(Priority::P1))));
    apply(&mut state, depends_on(task, dependency));
    apply(
        &mut state,
        comment(
            task,
            &format!("see #{}, @ada please check", dependency.short()),
        ),
    );
    apply(&mut state, moved(done, TaskState::Done));
    apply(&mut state, archive(done));
    let bundle: BundleId = apply(&mut state, create_bundle("Sync", BundleState::Draft))
        .id()
        .into();
    apply(&mut state, put_in_bundle(task, Some(bundle)));
    apply(&mut state, put_in_bundle(done, Some(bundle)));
    apply(&mut state, comment(bundle, "Feed sync first"));
    apply(&mut state, bundle_moved(bundle, BundleState::Open));
    Scenario {
        device: fixture.devices[0].key(),
        state,
        principal: fixture.founder.key(),
        events,
        task,
        dependency,
        done,
        bundle,
    }
}

#[test]
fn bundle_list_and_detail() {
    let scenario = scenario();
    let state = &scenario.state;
    insta::assert_json_snapshot!("bundle_list", Envelope::new(view::bundle_list(state, true)));
    let events: Vec<_> = scenario.events.values().cloned().collect();
    let detail = view::bundle_detail(
        state,
        scenario.device,
        &state.dependency_graph(),
        state.bundle(scenario.bundle).unwrap(),
        &events,
    );
    insta::assert_json_snapshot!("bundle_detail", Envelope::new(&detail));
}

#[test]
fn item_lists() {
    let scenario = scenario();
    let state = &scenario.state;
    let graph = state.dependency_graph();
    let all: Vec<_> = state
        .tasks()
        .map(|view| view::summary(state, &graph, view))
        .collect();
    insta::assert_json_snapshot!("task_list", Envelope::new(&all));
}

#[test]
fn task_search() {
    let scenario = scenario();
    let state = &scenario.state;
    let events: Vec<_> = scenario.events.values().cloned().collect();
    let query =
        wf_core::search::Query::parse("check feed", wf_core::search::SearchedText::FullText)
            .unwrap();
    let hits = wf_core::search::search(
        state,
        &query,
        &view::comment_texts(&events),
        wf_core::search::SearchScope::LiveAndArchived,
    );
    let graph = state.dependency_graph();
    let found: Vec<_> = hits
        .iter()
        .map(|hit| view::search_hit_view(state, &graph, hit))
        .collect();
    assert_eq!(found.len(), 1);
    insta::assert_json_snapshot!("task_search", Envelope::new(&found));
}

#[test]
fn live_item_detail() {
    let scenario = scenario();
    let state = &scenario.state;
    let TaskEntry::Live(item) = state.task(scenario.task).unwrap() else {
        panic!()
    };
    let events: Vec<_> = scenario.events.values().cloned().collect();
    let detail = view::task_detail(
        state,
        scenario.device,
        &state.dependency_graph(),
        &state.inbox(scenario.principal),
        item,
        &events,
        0,
    );
    insta::assert_json_snapshot!("task_detail", Envelope::new(&detail));
}

#[test]
fn dependency_detail_shows_backlinks_and_dependents() {
    let scenario = scenario();
    let state = &scenario.state;
    let TaskEntry::Live(item) = state.task(scenario.dependency).unwrap() else {
        panic!()
    };
    let events: Vec<_> = scenario.events.values().cloned().collect();
    let detail = view::task_detail(
        state,
        scenario.device,
        &state.dependency_graph(),
        &state.inbox(scenario.principal),
        item,
        &events,
        0,
    );
    insta::assert_json_snapshot!("dependency_detail", Envelope::new(&detail));
}

#[test]
fn events_and_status() {
    let scenario = scenario();
    let mut ordered: Vec<&Event> = scenario.events.values().collect();
    ordered.sort_by_key(|event| (event.content.hlc, event.id()));
    let events: Vec<_> = ordered
        .iter()
        .map(|event| view::event_view(&scenario.state, event, true, &HashMap::new()))
        .collect();
    insta::assert_json_snapshot!("log", Envelope::new(&events));
    insta::assert_json_snapshot!(
        "status",
        Envelope::new(view::status(
            &scenario.state,
            &scenario.state.dependency_graph(),
            view::StatusContext {
                removed_by: None,
                machine_faults: &Default::default(),
                merges: &[],
                awaited: &[],
                own: None,
                presence: None,
                now_ms: 0,
                daemon: false,
                waiting_on_you: 0,
                refolded: false,
                caches: None,
                checkout_targets: view::CheckoutTarget::new(
                    "main",
                    view::TargetNamedBy::Policy,
                    wf_vcs::TargetStanding::Behind { commits: 2 },
                    wf_vcs::Upstream::Wf
                )
                .into_iter()
                .collect(),
                inbox: &scenario.state.inbox(scenario.principal),
                gh: Some(view::GhProblem::NotLoggedIn),
                untested_nono: None,
            }
        ))
    );
    insta::assert_json_snapshot!("agents", Envelope::new(view::agent_views(&scenario.state)));
    let _ = scenario.done;
}

/// An approved task whose pull request waits for a review at the origin: on the item, in the
/// status and in the inbox.
#[test]
fn a_pull_request_at_the_origin() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let mut now = 2_000;
    let mut apply = |state: &mut State, body| {
        now += 1_000;
        let event = fixture.apply(state, 0, now, body);
        events.push(event.clone());
        event
    };
    apply(&mut state, define_agent("coder"));
    let task: TaskId = apply(&mut state, create("Implement feed sync")).id().into();
    let session = apply(&mut state, start_session("coder", task)).id().into();
    apply(&mut state, moved(task, TaskState::Review));
    let reviewed = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
    apply(&mut state, submit_session(session, reviewed));
    apply(&mut state, verdict(task, reviewed, Verdict::Approve));
    let merges = [wf_daemon::MergeProgress {
        item: task,
        step: wf_daemon::MergeStep::AtOrigin {
            url: "https://github.com/owner/repo/pull/12".to_string(),
            waits_for: wf_core::lifecycle::OriginWait::Review,
            auto_merge: wf_daemon::AutoMerge::Off,
        },
    }];
    let TaskEntry::Live(item) = state.task(task).unwrap() else {
        panic!()
    };
    let mut detail = view::task_detail(
        &state,
        fixture.devices[0].key(),
        &state.dependency_graph(),
        &state.inbox(fixture.founder.key()),
        item,
        &events,
        0,
    );
    detail.set_merging(view::merging(&state, &merges, task, now));
    let status = view::status(
        &state,
        &state.dependency_graph(),
        view::StatusContext {
            removed_by: None,
            inbox: &state.inbox(fixture.founder.key()),
            machine_faults: &Default::default(),
            merges: &merges,
            awaited: &[],
            own: None,
            presence: None,
            now_ms: now,
            daemon: true,
            waiting_on_you: 1,
            refolded: false,
            caches: None,
            checkout_targets: Vec::new(),
            gh: None,
            untested_nono: None,
        },
    );
    let inbox = view::inbox_views(
        &state,
        fixture.devices[0].key(),
        view::DaemonKept {
            held: &[],
            machine_faults: &Default::default(),
            merges: &merges,
        },
    );
    insta::assert_json_snapshot!(
        "at_origin",
        Envelope::new(serde_json::json!({
            "merging": detail.merging,
            "waiting": detail.waiting,
            "status_at_origin": status.at_origin,
            "inbox": inbox,
        }))
    );
}

/// A session that released with a note, and a verdict with the comment that says why; and how
/// the item went.
#[test]
fn outcomes_in_the_log() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let mut now = 2_000;
    let mut apply = |state: &mut State, body| {
        now += 1_000;
        let event = fixture.apply(state, 0, now, body);
        events.push(event.clone());
        event
    };
    apply(&mut state, define_agent("coder"));
    let item: TaskId = apply(&mut state, create("Implement feed sync")).id().into();
    let session = apply(&mut state, start_session("coder", item)).id().into();
    let note = apply(&mut state, comment(item, "the relay is down"))
        .id()
        .into();
    apply(
        &mut state,
        EventBody::SessionEnded(SessionEnded {
            session,
            reason: EndReason::Released,
            because: Some(note),
            head: None,
        }),
    );
    let commit = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
    let why = apply(&mut state, comment(item, "needs a test")).id().into();
    apply(
        &mut state,
        EventBody::Reviewed(Reviewed {
            task: item,
            commit: Some(commit),
            verdict: Verdict::RequestChanges,
            because: Some(why),
            round_limit_reached: None,
        }),
    );
    let comments = view::comment_texts(&events);
    let views: Vec<_> = events
        .iter()
        .rev()
        .take(4)
        .rev()
        .filter(|event| !matches!(event.content.body, EventBody::Commented(_)))
        .map(|event| view::event_view(&state, event, true, &comments))
        .collect();
    insta::assert_json_snapshot!("log_outcomes", Envelope::new(&views));
    insta::assert_json_snapshot!("stats", Envelope::new(view::stats_view(&state, 10_000)));
}

#[test]
fn sessions() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let item: TaskId = fixture
        .apply(&mut state, 0, 3_000, create("Implement feed sync"))
        .id()
        .into();
    let known = fixture.apply(&mut state, 0, 4_000, start_session("coder", item));
    fixture.apply(&mut state, 0, 5_000, start_session("coder", item));
    let sessions = view::session_views(&state, |session| {
        (session == known.id().into()).then(|| "opus".to_string())
    });
    insta::assert_json_snapshot!("sessions", Envelope::new(&sessions));
}

#[test]
fn agent_detail() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let mut apply = |state: &mut State, now, body| {
        events.push(fixture.apply(state, 0, now, body));
    };
    apply(&mut state, 2_000, define_agent("coder"));
    apply(&mut state, 3_000, define_agent_with("coder", &["rust"]));
    let item: TaskId = fixture
        .apply(&mut state, 0, 4_000, create("Implement feed sync"))
        .id()
        .into();
    apply(&mut state, 5_000, start_session("coder", item));
    let agent = state.agents().next().unwrap().0.clone();
    let detail = view::agent_detail(&state, &agent, &events, Some(fixture.devices[0].key()));
    insta::assert_json_snapshot!("agent_detail", Envelope::new(detail.unwrap()));
}

#[test]
fn blame() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let task: TaskId = fixture
        .apply(&mut state, 0, 3_000, create("Implement feed sync"))
        .id()
        .into();
    let mut session = |now| -> SessionId {
        fixture
            .apply(&mut state, 0, now, start_session("coder", task))
            .id()
            .into()
    };
    let (wrote, unreachable) = (session(4_000), session(5_000));
    let at = jiff::Timestamp::from_second(6).unwrap();
    let said = |kind, text: &str| SaidView {
        kind,
        text: text.into(),
    };
    let view = BlameView {
        file: "src/sync.rs".into(),
        line: 42,
        text: "    retry(peer);".into(),
        commit: Some(LineCommitView {
            commit: BlamedCommitView {
                id: "1".repeat(40),
                summary: "Retry a peer".into(),
                author: "@ada/coder".into(),
                at,
            },
            path: "src/feed.rs".into(),
        }),
        origin: OriginView::Merged {
            merge: "2".repeat(40),
        },
        task: Some(BlamedTaskView {
            id: task,
            title: "Implement feed sync".into(),
            state: "done".into(),
            archived: false,
        }),
        sessions: vec![BlamedSessionView {
            id: wrote,
            label: "@ada/coder/7c2k".into(),
            reports: vec![ReportView {
                comment: "q4tz".into(),
                kind: ReportKind::Note,
                step: None,
                at,
                text: "retries once".into(),
            }],
        }],
        passage: Some(PassageView {
            session: wrote,
            snapshot: "3".repeat(40),
            at: Some(at),
            likely: false,
            before: vec![said(SaidKind::Thought, "Peers drop out.")],
            calls: vec!["Edit  src/feed.rs".into()],
            files: vec![ChangedFile {
                path: "src/feed.rs".into(),
                change: FileChange::Modified,
                added: 1,
                removed: 0,
            }],
            after: vec![said(SaidKind::Message, "It retries now.")],
            open: "wf session watch 7c2k --at 333333333333".into(),
        }),
        not_found_in: vec![NotFoundView {
            session: unreachable,
            label: "@ada/coder/9d3m".into(),
            device: "laptop".into(),
            why: WhyNotFound::NoAnswer {
                reason: "it is offline".into(),
            },
        }],
    };
    insta::assert_json_snapshot!("blame", Envelope::new(&view));
}
