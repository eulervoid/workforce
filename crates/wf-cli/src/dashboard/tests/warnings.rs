//! Dashboard tests: warnings.

use super::support::*;
use crate::dashboard::app::{App, STATUS_LASTS_MS};
use crate::dashboard::snapshot::{Detail, MovedBack, Snapshot, moves_back};
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Color;
use wf_core::id::{CommentId, TaskId};
use wf_core::item::TaskState;

#[test]
fn a_move_back_to_open_warns_beside_the_latest_event() {
    let mut app = app();
    app.warn([conflict(1)]);
    insta::assert_snapshot!("moved_back", footer(&mut app, ROOMY));
    let (column, row) = find(&mut app, ROOMY, 24, "⚠ #aeaqca back to open");
    assert_eq!(row, LATEST);
    let style = Drawn::of(&mut app, ROOMY, 24).style_at(column, row);
    assert_eq!(style.fg, Some(Color::Yellow));
    // Several show the latest with a count, the reason cut to make room for it.
    app.warn([conflict(2)]);
    insta::assert_snapshot!("moved_back_twice", footer(&mut app, 60));
}

#[test]
fn a_warning_outlasts_a_status_and_goes_with_a_key() {
    let mut app = app();
    app.warn([conflict(1)]);
    app.refresh(Snapshot {
        now_ms: NOW_MS + STATUS_LASTS_MS * 10,
        ..snapshot()
    });
    assert!(footer(&mut app, ROOMY).contains("back to open"));
    press(&mut app, KeyCode::Char('j'));
    assert!(!footer(&mut app, ROOMY).contains("back to open"));
}

#[test]
fn a_click_on_a_warning_opens_its_item_and_ends_the_warning() {
    let mut app = app();
    app.warn([conflict(1), conflict(2)]);
    let (column, row) = find(&mut app, ROOMY, 24, "⚠ #aibaea");
    app.hover(column, row);
    // Under the pointer, the warning stays rather than giving way to its tip.
    assert!(footer(&mut app, ROOMY).contains("⚠ #aibaea back to open"));
    app.click(column, row);
    assert_eq!(
        app.on_screen().map(|opened| opened.detail),
        Some(Detail::Item(TaskId::from_bytes([2; 32])))
    );
    // The other one is left.
    assert!(footer(&mut app, ROOMY).contains("⚠ #aeaqca back to open"));
}

#[test]
fn a_tip_takes_the_place_of_a_warning_while_it_shows() {
    let mut app = app();
    app.warn([conflict(1)]);
    let (deny, row) = find(&mut app, ROOMY, 24, "a / d");
    app.hover(deny + 4, row);
    assert_tip(&mut app, "deny the request");
    assert!(!footer(&mut app, ROOMY).contains("back to open"));
    app.hover(0, 0);
    assert!(footer(&mut app, ROOMY).contains("back to open"));
}

#[test]
fn only_new_daemon_moves_from_review_back_to_open_with_a_reason_warn() {
    use wf_core::event::{Event, EventBody};
    use wf_core::identity::Actor;
    use wf_core::testing::{Fixture, comment, create, moved};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let apply = |state: &mut wf_core::state::State, events: &mut Vec<Event>, body| {
        let event = fixture.apply(state, 0, 2_000 + events.len() as u64, body);
        events.push(event.clone());
        event
    };
    let created = apply(&mut state, &mut events, create("Conflicts"));
    let item = TaskId::from(created.id());
    apply(&mut state, &mut events, moved(item, TaskState::Review));
    let daemon = Actor::Daemon(fixture.founder.key());
    let note = fixture.author_as(
        &state,
        0,
        daemon.clone(),
        3_000,
        comment(
            item,
            "Merging into main conflicts in README.md. The next session resolves it.",
        ),
    );
    let mut back = moved(item, TaskState::Open);
    if let EventBody::TaskMoved(back) = &mut back {
        back.because = Some(CommentId::from(note.id()));
    }
    let back = fixture.author_as(&state, 0, daemon, 3_001, back);
    let new = vec![note, back];
    events.extend(new.clone());
    // The events of the item, as the workspace gives them: all of them here.
    let item_events = |_| events.as_slice();

    let warned = vec![MovedBack {
        item,
        reason: "merging into main conflicts in README.md".to_owned(),
    }];
    assert_eq!(moves_back(&new, &item_events), warned);
    // Read against the events of its item only, and not warned of again: a move read at an
    // earlier refresh is not among the new events.
    assert_eq!(moves_back(&[], &item_events), Vec::new());
    // Nor does one the principal made.
    let by_principal = fixture.author(&state, 0, 3_002, moved(item, TaskState::Open));
    events.push(by_principal.clone());
    let item_events = |_| events.as_slice();
    assert_eq!(moves_back(&[by_principal], &item_events), Vec::new());
}

#[test]
fn the_header_says_how_the_checkouts_target_stands_against_wfs() {
    use crate::view::{CheckoutTarget, TargetNamedBy};
    use wf_vcs::TargetStanding;

    let mut app = app();
    let header = |app: &mut App| screen(app, ROOMY, 24).lines().next().unwrap().to_owned();
    app.refresh(Snapshot {
        checkout_targets: CheckoutTarget::new(
            "main",
            TargetNamedBy::Policy,
            TargetStanding::Ahead { commits: 3 },
            wf_vcs::Upstream::Wf,
        )
        .into_iter()
        .collect(),
        ..snapshot()
    });
    insta::assert_snapshot!("checkout_ahead", header(&mut app));
    let (column, row) = find(&mut app, ROOMY, 24, "⚠ main 3 ahead");
    let style = Drawn::of(&mut app, ROOMY, 24).style_at(column, row);
    assert_eq!(style.fg, Some(Color::Yellow));
    app.refresh(Snapshot {
        checkout_targets: CheckoutTarget::new(
            "main",
            TargetNamedBy::Policy,
            TargetStanding::Behind { commits: 2 },
            wf_vcs::Upstream::Wf,
        )
        .into_iter()
        .collect(),
        ..snapshot()
    });
    insta::assert_snapshot!("checkout_behind", header(&mut app));
    app.refresh(Snapshot {
        checkout_targets: CheckoutTarget::new(
            "main",
            TargetNamedBy::Policy,
            TargetStanding::Same,
            wf_vcs::Upstream::Wf,
        )
        .into_iter()
        .collect(),
        ..snapshot()
    });
    assert!(!header(&mut app).contains("main"), "{}", header(&mut app));
}

#[test]
fn the_header_names_each_target_that_stands_apart_and_the_rows_what_goes_into_another() {
    use crate::view::{CheckoutTarget, TargetNamedBy};
    use wf_vcs::{TargetStanding, Upstream};

    let mut app = app();
    let ahead = TargetStanding::Ahead { commits: 3 };
    let mut taken = with_items();
    taken.checkout_targets = [
        CheckoutTarget::new("main", TargetNamedBy::Policy, ahead, Upstream::Wf),
        CheckoutTarget::new(
            "release",
            TargetNamedBy::Items,
            TargetStanding::OnlyInCheckout,
            Upstream::Wf,
        ),
    ]
    .into_iter()
    .flatten()
    .collect();
    let task = &mut taken.items[0].items[0];
    task.target = Some(wf_core::testing::branch("release"));
    let title = task.title.clone();
    app.refresh(taken.clone());
    let shown = screen(&mut app, 200, 24);
    let header = shown.lines().next().unwrap();
    assert!(
        header.contains("⚠ main 3 ahead of wf: git push wf main"),
        "{header}"
    );
    assert!(
        header.contains("⚠ release not in wf: git push wf release"),
        "{header}"
    );
    press(&mut app, KeyCode::Char('2'));
    app.refresh(taken);
    let shown = screen(&mut app, 200, 24);
    assert!(shown.contains(&format!("{title} → release")), "{shown}");
}
