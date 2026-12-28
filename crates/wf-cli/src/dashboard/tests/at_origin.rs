//! Dashboard tests: approved work whose pull request is open at the origin, in merge mode
//! `origin`: on the Now tab, on its item, and `b`, which opens the pull request.

use super::support::*;
use crate::dashboard::app::{App, Effect, NowRow};
use crate::dashboard::snapshot::{
    Detail, InView, InboxEntry, MergingEntry, Snapshot, Sources, Wanted,
};
use crate::view::{MergingView, PullRequestView};
use jiff::tz::TimeZone;
use ratatui::crossterm::event::KeyCode;
use wf_core::id::TaskId;
use wf_core::item::TaskState;
use wf_core::lifecycle::OriginWait;
use wf_core::session::{CommitId, Verdict};
use wf_core::testing::*;
use wf_daemon::{MergeProgress, MergeStep};

fn url(number: u8) -> String {
    format!("https://github.com/owner/repo/pull/{number}")
}

fn pull_request(number: u8, waits_for: OriginWait, waits_on_you: bool) -> PullRequestView {
    PullRequestView {
        url: url(number),
        waits_for,
        waits_on_you,
        auto_merge_refused: None,
    }
}

/// [`snapshot`] with the pull request of `#parse` waiting for a review, which waits on the
/// principal, and that of `#spans` for its checks, which does not.
fn with_pull_requests() -> Snapshot {
    let (parse, spans) = (item(1, "Parse config lazily"), item(2, "Fix error spans"));
    let review = pull_request(12, OriginWait::Review, true);
    let mut waiting = snapshot().waiting;
    waiting.push(InboxEntry::AtOrigin {
        item: parse.clone(),
        pull_request: review.clone(),
    });
    Snapshot {
        waiting,
        merging: vec![
            MergingEntry {
                item: parse,
                merging: MergingView::AtOrigin(review),
            },
            MergingEntry {
                item: spans,
                merging: MergingView::AtOrigin(pull_request(13, OriginWait::Origin, false)),
            },
        ],
        ..snapshot()
    }
}

/// Selects `row` on the Now tab.
fn select(app: &mut App, row: &NowRow) {
    let at = app
        .now_rows()
        .iter()
        .position(|listed| listed == row)
        .expect("the row is listed");
    press(app, KeyCode::Char('g'));
    for _ in 0..at {
        press(app, KeyCode::Char('j'));
    }
    assert_eq!(app.now.selection.get(), Some(row));
}

#[test]
fn what_waits_at_the_origin_on_the_principal_waits_on_them_and_every_pull_request_is_listed() {
    for width in [60, 120] {
        let mut app = App::new(with_pull_requests(), TimeZone::UTC);
        let shown = screen(&mut app, width, 50);
        let waiting = shown.find("WAITING ON YOU").expect(&shown);
        let at_origin = shown.find("AT ORIGIN").expect(&shown);
        assert!(waiting < at_origin, "{shown}");
        assert!(!shown.contains("MERGE CHECKS"), "{shown}");
        let (above, below) = shown.split_at(at_origin);
        assert!(
            above[waiting..].contains("a review is required at the"),
            "{shown}"
        );
        assert!(below.contains("Parse config lazily"), "{shown}");
        assert!(below.contains("a review is required"), "{shown}");
        assert!(below.contains(&url(12)), "{shown}");
        assert!(below.contains("Fix error spans"), "{shown}");
        assert!(below.contains(&url(13)), "{shown}");
    }
}

#[test]
fn b_opens_the_pull_request_of_the_entry_or_of_the_item() {
    let mut app = App::new(with_pull_requests(), TimeZone::UTC);
    app.resize(120, 50);
    let parse = item(1, "Parse config lazily").id;
    let waiting = with_pull_requests()
        .waiting
        .iter()
        .find(|entry| matches!(entry, InboxEntry::AtOrigin { .. }))
        .unwrap()
        .key();
    select(&mut app, &NowRow::Waiting(waiting));
    assert!(footer(&mut app, 120).contains("b pull request"));
    assert_eq!(
        press(&mut app, KeyCode::Char('b')),
        Some(Effect::OpenPullRequest { url: url(12) })
    );
    assert_eq!(app.wanted().detail, Some(Detail::Task(parse)));

    let spans = item(2, "Fix error spans").id;
    select(&mut app, &NowRow::Merging(spans));
    assert_eq!(
        press(&mut app, KeyCode::Char('b')),
        Some(Effect::OpenPullRequest { url: url(13) })
    );

    // A session is no pull request.
    let mut app = App::new(snapshot(), TimeZone::UTC);
    app.resize(120, 50);
    assert!(!footer(&mut app, 120).contains("pull request"));
    assert_eq!(press(&mut app, KeyCode::Char('b')), None);
}

#[test]
fn the_snapshot_has_what_waits_at_the_origin_and_the_item_says_it_in_its_notices() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut now = 2_000;
    let mut apply = |state: &mut wf_core::state::State, body| {
        now += 1_000;
        let event = fixture.author(state, 0, now, body);
        state
            .receive(event.clone(), wf_core::state::Trust::Untrusted)
            .unwrap();
        event
    };
    apply(&mut state, define_agent("coder"));
    let mut approved = |state: &mut wf_core::state::State, title: &str| -> TaskId {
        let id: TaskId = apply(state, create(title)).id().into();
        let session = apply(state, start_session("coder", id)).id().into();
        apply(state, moved(id, TaskState::Review));
        let reviewed = CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap());
        apply(state, submit_session(session, reviewed));
        apply(state, verdict(id, reviewed, Verdict::Approve));
        id
    };
    let reviewed = approved(&mut state, "Reviewed at the origin");
    let checked = approved(&mut state, "Checked at the origin");
    let at_origin = |item, number, waits_for| MergeProgress {
        item,
        step: MergeStep::AtOrigin {
            url: url(number),
            waits_for,
            auto_merge: wf_daemon::AutoMerge::Off,
        },
    };
    let merges = [
        at_origin(checked, 13, OriginWait::Origin),
        at_origin(reviewed, 12, OriginWait::FailingCheck),
    ];
    let graph = state.dependency_graph();
    let inbox = state.inbox(fixture.founder.key());
    let sources = Sources {
        removed_by: None,
        state: &state,
        graph: &graph,
        inbox: &inbox,
        detail_events: &[],
        comment_texts: &Default::default(),
        event: &|_| None,
        own: fixture.devices[0].key(),
        merges: &merges,
        machine_faults: &Default::default(),
        now_ms: 61_000,
        detail_width: 80,
    };
    let wanted = Wanted {
        detail: Some(Detail::Task(reviewed)),
        listing: None,
    };
    let snapshot = Snapshot::take(&sources, &[], &[], None, Vec::new(), wanted);
    let waiting: Vec<(TaskId, &str)> = snapshot
        .waiting
        .iter()
        .filter_map(|entry| {
            let InboxEntry::AtOrigin { item, pull_request } = entry else {
                return None;
            };
            Some((item.id, pull_request.url.as_str()))
        })
        .collect();
    assert_eq!(
        waiting,
        [(reviewed, url(12).as_str())],
        "only the failing check waits on the principal"
    );
    assert_eq!(snapshot.merging.len(), 2);
    let Some(InView::Task { text, .. }) = snapshot.in_view else {
        panic!("the item is in view");
    };
    let text = text.as_str();
    // The URL goes on under its own indent at this width.
    assert!(
        text.contains("merging: waits at origin · a check failed ·"),
        "{text}"
    );
    let plain = anstream::adapter::strip_str(text).to_string();
    let notice = format!("  ┃ waits at origin · a check failed\n  ┃ {}\n", url(12));
    assert!(plain.contains(&notice), "{plain}");
}
