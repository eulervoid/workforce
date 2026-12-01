//! Dashboard tests: tasks grouped by bundle, and the keys on a bundle's row.

use std::collections::BTreeMap;

use super::support::*;
use crate::cli::TaskGrouping;
use crate::dashboard::app::{App, ItemRow};
use crate::dashboard::snapshot::Snapshot;
use crate::view::{BundleRefView, BundleSummary, ItemGroup, ItemSummary, ProgressView};
use ratatui::crossterm::event::KeyCode;
use wf_core::graph::{HeldBy, Readiness};
use wf_core::id::{BundleId, TaskId};
use wf_core::item::{BundleState, Priority, TaskState};

fn bundle_id(seed: u8) -> BundleId {
    BundleId::from_bytes([seed; 32])
}

fn task_id(seed: u8) -> TaskId {
    TaskId::from_bytes([seed; 32])
}

fn bundle(
    seed: u8,
    title: &str,
    state: BundleState,
    priority: Option<Priority>,
    tasks: &[(TaskState, usize)],
) -> BundleSummary {
    BundleSummary {
        id: bundle_id(seed),
        title: title.to_owned(),
        state,
        priority,
        progress: ProgressView {
            tasks: tasks.iter().copied().collect::<BTreeMap<_, _>>(),
            steps: None,
        },
        archived: false,
    }
}

fn in_bundle(task: ItemSummary, bundle: &BundleSummary) -> ItemSummary {
    ItemSummary {
        bundle: Some(BundleRefView {
            id: bundle.id,
            title: bundle.title.clone(),
            state: bundle.state,
            priority: bundle.priority,
        }),
        ..task
    }
}

/// Three bundles: `Several principals`, open, with a done task and two open ones listed; `Plan for
/// later`, a draft holding its one task; `Empty`, open without tasks. And a task in no bundle.
fn with_bundles() -> Snapshot {
    let principals = bundle(
        40,
        "Several principals",
        BundleState::Open,
        Some(Priority::P1),
        &[(TaskState::Open, 2), (TaskState::Done, 1)],
    );
    let later = bundle(
        41,
        "Plan for later",
        BundleState::Draft,
        Some(Priority::P2),
        &[(TaskState::Open, 1)],
    );
    let empty = bundle(42, "Empty", BundleState::Open, None, &[]);
    let mut snapshot = snapshot();
    snapshot.items = vec![ItemGroup {
        group: "unused while grouped by bundle".to_owned(),
        items: vec![
            ItemSummary {
                priority: Some(Priority::P1),
                readiness: Some(Readiness::Ready),
                ..in_bundle(item_row(4, "Dashboard", TaskState::Open), &principals)
            },
            ItemSummary {
                readiness: Some(Readiness::Blocked),
                ..in_bundle(
                    item_row(5, "Session subscription", TaskState::Open),
                    &principals,
                )
            },
            ItemSummary {
                readiness: Some(Readiness::Held(HeldBy::Bundle(later.id))),
                ..in_bundle(item_row(6, "Write the plan", TaskState::Open), &later)
            },
            ItemSummary {
                readiness: Some(Readiness::Ready),
                ..item_row(7, "Loose task", TaskState::Open)
            },
        ],
    }];
    snapshot.bundles = vec![principals, later, empty];
    snapshot
}

/// The dashboard on the Items tab, grouped by bundle.
fn bundles_app() -> App {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('o'));
    assert_eq!(
        item_listing(&app).map(|listing| listing.grouping),
        Some(TaskGrouping::Bundle)
    );
    app.refresh(with_bundles());
    app
}

#[test]
fn grouped_by_bundle_each_bundle_is_a_row_above_its_tasks_and_tasks_without_one_come_last() {
    let mut app = bundles_app();
    assert_eq!(
        app.item_rows(),
        vec![
            ItemRow::Bundle(bundle_id(40)),
            ItemRow::Task(task_id(4)),
            ItemRow::Task(task_id(5)),
            ItemRow::Bundle(bundle_id(41)),
            ItemRow::Task(task_id(6)),
            ItemRow::Bundle(bundle_id(42)),
            ItemRow::Task(task_id(7)),
        ]
    );
    insta::assert_snapshot!("bundles", screen(&mut app, 72, 20));
}

#[test]
fn a_held_task_says_what_holds_it() {
    let mut app = bundles_app();
    let shown = screen(&mut app, 72, 20);
    let line = shown
        .lines()
        .find(|line| line.contains("Write the plan"))
        .unwrap();
    assert!(line.contains("held: bundle draft"), "{line}");
}

#[test]
fn a_filter_leaves_out_the_bundles_without_a_task_that_passes() {
    let mut app = bundles_app();
    press(&mut app, KeyCode::Char('F'));
    assert_eq!(
        app.item_rows(),
        vec![
            ItemRow::Bundle(bundle_id(40)),
            ItemRow::Task(task_id(4)),
            ItemRow::Task(task_id(7)),
        ]
    );
}

#[test]
fn space_marks_tasks_and_passes_over_bundles() {
    let mut app = bundles_app();
    // The cursor starts on the first bundle, which is not marked.
    press(&mut app, KeyCode::Char(' '));
    assert!(app.marked_items().is_empty());
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(app.marked_items(), vec![task_id(4), task_id(5)]);
}

#[test]
fn enter_on_a_bundle_opens_it_as_wf_bundle_show_prints_it() {
    use crate::cli::TaskOrder;
    use crate::dashboard::snapshot::{
        Detail, InView, ItemListing, Listing, Snapshot, Sources, Wanted,
    };
    use wf_core::event::Change;
    use wf_core::testing::{Fixture, create, create_bundle, edit};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let bundle: BundleId = fixture
        .apply(
            &mut state,
            0,
            1_000,
            create_bundle("Several principals", BundleState::Open),
        )
        .id()
        .into();
    let task: TaskId = fixture
        .apply(&mut state, 0, 1_000, create("Member invites"))
        .id()
        .into();
    fixture.apply(
        &mut state,
        0,
        1_000,
        edit(task, Change::Bundle(Some(bundle))),
    );
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('o'));
    let take = |wanted: Wanted| {
        let graph = state.dependency_graph();
        let inbox = state.inbox(fixture.founder.key());
        let sources = Sources {
            state: &state,
            graph: &graph,
            inbox: &inbox,
            detail_events: &[],
            comment_texts: &Default::default(),
            event: &|_| None,
            own: fixture.devices[0].key(),
            merges: &[],
            now_ms: NOW_MS,
            detail_width: 80,
        };
        Snapshot::take(&sources, &[], &Default::default(), &[], None, None, wanted)
    };
    assert_eq!(
        app.wanted().listing,
        Some(Listing::Items(ItemListing {
            grouping: TaskGrouping::Bundle,
            order: TaskOrder::Priority,
            search: None,
        }))
    );
    app.refresh(take(app.wanted()));
    assert_eq!(
        app.item_rows(),
        vec![ItemRow::Bundle(bundle), ItemRow::Task(task)]
    );
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Bundle(bundle)));
    let snapshot = take(app.wanted());
    let Some(InView::Bundle { id, text }) = &snapshot.in_view else {
        panic!("not a bundle: {:?}", snapshot.in_view);
    };
    assert_eq!(*id, bundle);
    assert!(text.contains("Several principals"), "{text}");
    assert!(text.contains("Member invites"), "{text}");
    app.refresh(snapshot);
    let shown = screen(&mut app, 120, 20);
    assert!(shown.contains("Member invites"), "{shown}");
}
