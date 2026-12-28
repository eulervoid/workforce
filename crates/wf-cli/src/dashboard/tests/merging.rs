//! Dashboard tests: the approved work in the merge, on the Now tab and on its item.

use super::support::*;
use crate::dashboard::app::{App, Effect, NowRow};
use crate::dashboard::snapshot::{
    Detail, InView, InboxEntry, MergingEntry, Snapshot, Sources, Wanted,
};
use crate::view::MergingView;
use jiff::tz::TimeZone;
use ratatui::crossterm::event::KeyCode;
use wf_core::id::{HashId, TaskId};
use wf_core::inbox::InboxKind;
use wf_core::item::TaskState;
use wf_core::name::CommandName;
use wf_core::testing::*;
use wf_daemon::{MergeProgress, MergeStep};

/// [`snapshot`] with `#parse` running its second check and `#spans` queued behind it.
fn with_merges() -> Snapshot {
    let (parse, spans) = (item(1, "Parse config lazily"), item(2, "Fix error spans"));
    Snapshot {
        merging: vec![
            MergingEntry {
                item: parse.clone(),
                merging: MergingView::Checking {
                    check: "test".to_owned(),
                    number: 2,
                    of: 4,
                    for_ms: 125_000,
                },
            },
            MergingEntry {
                item: spans,
                merging: MergingView::Queued {
                    behind: Some(parse.id),
                },
            },
        ],
        ..snapshot()
    }
}

#[test]
fn merge_checks_list_the_check_running_and_what_waits_its_turn_below_working() {
    let mut app = App::new(with_merges(), TimeZone::UTC);
    let shown = screen(&mut app, 60, 40);
    let section = shown.find("MERGE CHECKS").expect(&shown);
    assert!(shown.find("WORKING").unwrap() < section, "{shown}");
    let below = &shown[section..];
    assert!(below.contains("Parse config lazily"), "{shown}");
    assert!(
        below.contains("checks running · test (2 of 4), 2m"),
        "{shown}"
    );
    assert!(below.contains("Fix error spans"), "{shown}");
    assert!(
        below.contains(&format!(
            "queued behind #{}",
            TaskId::from_bytes([1; 32]).short()
        )),
        "{shown}"
    );

    // Gone with the merge: the section shows only while something is in it.
    app.refresh(snapshot());
    assert!(!screen(&mut app, 60, 40).contains("MERGE CHECKS"));
}

#[test]
fn enter_on_a_merge_opens_its_item() {
    let mut app = App::new(with_merges(), TimeZone::UTC);
    app.resize(60, 40);
    let rows = app.now_rows();
    let parse = item(1, "Parse config lazily").id;
    let at = rows
        .iter()
        .position(|row| *row == NowRow::Merging(parse))
        .expect("a row per merge");
    assert!(
        matches!(rows[at - 1], NowRow::Session(_)),
        "after the sessions: {rows:?}"
    );
    press(&mut app, KeyCode::Char('g'));
    for _ in 0..at {
        press(&mut app, KeyCode::Char('j'));
    }
    assert_eq!(app.now.selection.get(), Some(&NowRow::Merging(parse)));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Task(parse)));
}

#[test]
fn t_tries_a_merge_that_failed_and_shows_only_where_it_does_something() {
    let parse = item(1, "Parse config lazily");
    let failed = |merging| Snapshot {
        waiting: vec![InboxEntry::Notice {
            item: parse.clone(),
            kind: InboxKind::CannotMerge,
            what: "the agent is locked".to_owned(),
        }],
        merging,
        ..snapshot()
    };
    let mut app = App::new(failed(Vec::new()), TimeZone::UTC);
    app.resize(120, 40);
    let retry = Some(Effect::RetryMerge { item: parse.id });
    assert!(footer(&mut app, 120).contains("t try merge"));
    assert_eq!(press(&mut app, KeyCode::Char('t')), retry);
    // On the open item too.
    press(&mut app, KeyCode::Enter);
    assert!(footer(&mut app, 120).contains("t try merge"));
    assert_eq!(press(&mut app, KeyCode::Char('t')), retry);

    // While it is tried, there is nothing to try.
    app.refresh(failed(vec![MergingEntry {
        item: parse.clone(),
        merging: MergingView::Merging,
    }]));
    assert!(!footer(&mut app, 120).contains("try merge"));
    assert_eq!(press(&mut app, KeyCode::Char('t')), None);

    // Nor on an item whose merge did not fail.
    let mut app = App::new(snapshot(), TimeZone::UTC);
    app.resize(120, 40);
    assert!(!footer(&mut app, 120).contains("try merge"));
    assert_eq!(press(&mut app, KeyCode::Char('t')), None);
}

#[test]
fn the_snapshot_shows_the_merges_of_items_in_review_and_their_line_in_the_item_detail() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let apply = |state: &mut wf_core::state::State, body| {
        let event = fixture.author(state, 0, 2_000, body);
        state
            .receive(event.clone(), wf_core::state::Trust::Untrusted)
            .unwrap();
        event
    };
    let in_review = |state: &mut wf_core::state::State, title: &str| -> TaskId {
        let id: TaskId = apply(state, create(title)).id().into();
        apply(state, moved(id, TaskState::Review));
        id
    };
    let checked = in_review(&mut state, "Checked");
    let queued = in_review(&mut state, "Queued");
    let merged = in_review(&mut state, "Merged");
    apply(&mut state, moved(merged, TaskState::Done));
    // The daemon still names the merged item, as it would just after writing the merge.
    let merges = [
        MergeProgress {
            item: merged,
            step: MergeStep::Merging,
        },
        MergeProgress {
            item: checked,
            step: MergeStep::Checking {
                check: CommandName::new("clippy").unwrap(),
                number: 1,
                of: 2,
                since_ms: 1_000,
            },
        },
        MergeProgress {
            item: queued,
            step: MergeStep::Queued {
                behind: Some(checked),
            },
        },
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
        detail: Some(Detail::Task(checked)),
        listing: None,
    };
    let snapshot = Snapshot::take(&sources, &[], &[], None, Vec::new(), wanted);
    let listed: Vec<(TaskId, &MergingView)> = snapshot
        .merging
        .iter()
        .map(|entry| (entry.item.id, &entry.merging))
        .collect();
    assert_eq!(
        listed,
        [
            (
                checked,
                &MergingView::Checking {
                    check: "clippy".to_owned(),
                    number: 1,
                    of: 2,
                    for_ms: 60_000,
                }
            ),
            (
                queued,
                &MergingView::Queued {
                    behind: Some(checked)
                }
            ),
        ],
        "the merged item is left out"
    );
    let Some(InView::Task { text, .. }) = snapshot.in_view else {
        panic!("the item is in view");
    };
    let text = text.as_str();
    assert!(
        text.contains("merging: checks running · clippy (1 of 2), 1m"),
        "{text}"
    );
}
