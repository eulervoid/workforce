//! Dashboard tests: agents.

use super::support::*;
use crate::dashboard::app::{AgentRow, App, NowRow, Wheel};
use crate::dashboard::snapshot::{Detail, Listing, Snapshot};
use ratatui::crossterm::event::KeyCode;
use wf_core::id::{SessionId, TaskId};
use wf_harness::Permission;

#[test]
fn the_agents_tab_lists_each_agent_with_its_sessions() {
    let mut app = app();
    press(&mut app, KeyCode::Char('3'));
    assert_eq!(app.wanted().listing, Some(Listing::Agents));
    app.refresh(with_agents());
    insta::assert_snapshot!("agents", screen(&mut app, 60, 16));
    // An agent opens on its definition, a session on its transcript.
    press(&mut app, KeyCode::Enter);
    assert!(
        matches!(app.wanted().detail, Some(Detail::Agent(agent)) if agent.name.as_str() == "coder")
    );
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        app.agents.selection.get(),
        Some(&AgentRow::Session(SessionId::from_bytes([11; 32])))
    );
    // The keys of a session work here too.
    assert_eq!(
        read_then_press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char('k'));
    // A session that ended cannot be stopped.
    assert_eq!(press(&mut app, KeyCode::Char('x')), None);
    assert!(app.prompt.is_none());
}

/// The first line of the detail as drawn, beside the list or alone: where it is scrolled to.
fn top_of_detail(app: &mut App, width: u16) -> String {
    Drawn::of(app, width, 24)
        .lines()
        .iter()
        .map(|line| line.rsplit('│').next().unwrap_or_default().trim())
        .find(|line| line.starts_with("line "))
        .unwrap_or_default()
        .to_owned()
}

/// `snapshot` with the item `id` in view, forty lines long.
fn with_long_item(mut snapshot: Snapshot, id: TaskId) -> Snapshot {
    snapshot.in_view = Some(item_in_view(
        id,
        (1..=40)
            .map(|line| format!("line {line}\n"))
            .collect::<String>(),
        None,
    ));
    snapshot
}

#[test]
fn the_wheel_moves_what_is_under_the_pointer() {
    let mut app = app();
    app.resize(130, 24);
    let dashboard = TaskId::from_bytes([4; 32]);
    let item = Detail::Item(dashboard);
    let blocked = Detail::Item(TaskId::from_bytes([5; 32]));
    // Over the detail beside the list, the wheel scrolls it and leaves the keys with the list.
    // The coder's permission request is selected, beside it the coder's item.
    let parse = app.snapshot.working[0].item;
    app.refresh(with_long_item(snapshot(), parse));
    // The first three rows of it are the request.
    app.wheel(100, Wheel::Down);
    app.wheel(100, Wheel::Down);
    assert_eq!(top_of_detail(&mut app, 130), "line 4");
    assert!(app.list_has_keys());
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_long_item(with_items(), dashboard));
    app.wheel(100, Wheel::Down);
    app.wheel(100, Wheel::Down);
    assert_eq!(top_of_detail(&mut app, 130), "line 7");
    assert!(app.list_has_keys());
    // Over the list, the wheel scrolls it; the keys, the selection and the detail stay.
    app.wheel(10, Wheel::Down);
    assert!(app.list_has_keys());
    assert_eq!(app.wanted().detail, Some(item.clone()));
    assert_eq!(top_of_detail(&mut app, 130), "line 7");
    // The keys move the selection, whose detail takes the place of the one scrolled.
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.wanted().detail, Some(blocked));
    press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.wanted().detail, Some(item.clone()));
    assert_eq!(top_of_detail(&mut app, 130), "line 1");
    // Over the detail of a flag, the wheel scrolls the detail it opens.
    press(&mut app, KeyCode::Char('1'));
    app.refresh(with_long_item(snapshot(), dashboard));
    press(&mut app, KeyCode::Char('G'));
    assert!(matches!(app.now.selection.get(), Some(NowRow::Flag(_))));
    app.wheel(100, Wheel::Down);
    assert_eq!(app.wanted().detail, Some(item.clone()));
    assert_eq!(top_of_detail(&mut app, 130), "line 4");
    press(&mut app, KeyCode::Esc);
    assert!(app.list_has_keys());
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_long_item(with_items(), dashboard));
    // In a narrow window the wheel moves what is on screen, wherever the pointer is.
    app.resize(60, 24);
    app.wheel(50, Wheel::Down);
    assert!(app.list_has_keys());
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Enter);
    app.wheel(10, Wheel::Down);
    assert_eq!(top_of_detail(&mut app, 60), "line 4");
}
