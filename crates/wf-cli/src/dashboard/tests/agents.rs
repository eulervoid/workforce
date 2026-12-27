//! Dashboard tests: agents.

use super::support::*;
use crate::dashboard::act;
use crate::dashboard::app::{AgentRow, App, Effect, Kept, NowRow, Unsent, Wheel};
use crate::dashboard::snapshot::{Detail, Listing, Snapshot};
use crate::theme;
use ratatui::crossterm::event::KeyCode;
use ratatui::style::Color;
use wf_core::id::{SessionId, TaskId};
use wf_core::identity::PrincipalSigner;
use wf_core::stats::{AgentStats, ProjectStats};
use wf_core::testing::{Fixture, define_agent};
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

/// The app on the Agents tab, showing `snapshot`.
fn agents_tab(snapshot: Snapshot) -> App {
    let mut app = app();
    press(&mut app, KeyCode::Char('3'));
    app.refresh(snapshot);
    app
}

#[test]
fn the_agents_tab_opens_with_the_summary_of_wf_stats_and_compares_the_agents() {
    let mut app = agents_tab(with_agents());
    insta::assert_snapshot!("agents_wide", screen(&mut app, 100, 30));
    // Beside the detail, where the list is narrower.
    insta::assert_snapshot!("agents_beside_detail", screen(&mut app, 120, 40));
    insta::assert_snapshot!("agents_narrow", screen(&mut app, 40, 40));

    // The bars keep their colors, also on the agent selected.
    let drawn = Drawn::of(&mut app, 100, 30);
    let (column, row) = drawn.find("$324.18* █");
    let color = |style: anstyle::Style| ratatui::style::Style::from(style).fg;
    let bar = drawn.style_at(column + 9, row);
    assert_eq!(bar.fg, color(theme::share()));
    assert_eq!(bar.bg, Some(Color::Reset));
    let (column, row) = drawn.find("█ model");
    assert_eq!(drawn.style_at(column, row).fg, color(theme::model_time()));
}

#[test]
fn in_a_low_window_the_summary_leaves_the_agents_on_screen() {
    let mut app = agents_tab(with_agents());
    for height in [10, 12, 14, 18, 24] {
        for width in [40, 60, 120] {
            let screen = screen(&mut app, width, height);
            assert!(screen.contains("coder"), "{width}x{height}\n{screen}");
            assert!(screen.contains("$324.18*"), "{width}x{height}\n{screen}");
        }
    }
}

#[test]
fn a_footnote_without_room_under_the_summary_is_below_the_agents() {
    let mut app = agents_tab(with_agents());
    assert!(!screen(&mut app, 60, 20).contains("* leaves out"));
    app.wheel(10, Wheel::Down);
    app.wheel(10, Wheel::Down);
    app.wheel(10, Wheel::Down);
    let screen = screen(&mut app, 60, 20);
    let footnote = screen.find("* leaves out").expect(&screen);
    assert!(
        screen.find("Archive by category").unwrap() < footnote,
        "{screen}"
    );
}

#[test]
fn a_click_on_the_figures_of_an_agent_selects_it() {
    let mut app = agents_tab(with_agents());
    let (column, row) = find(&mut app, 60, 24, "$26.98");
    app.click(column, row);
    assert!(
        matches!(app.agents.selection.get(), Some(AgentRow::Agent(id)) if id.name.as_str() == "reviewer")
    );
    let (column, row) = find(&mut app, 60, 24, "Fix error spans");
    app.click(column, row);
    assert_eq!(
        app.agents.selection.get(),
        Some(&AgentRow::Session(SessionId::from_bytes([12; 32])))
    );
}

#[test]
fn without_sessions_the_agents_tab_has_no_figures() {
    let mut snapshot = with_agents();
    snapshot.stats = ProjectStats::default();
    for agent in &mut snapshot.agents {
        agent.stats = AgentStats::default();
        agent.sessions.clear();
    }
    let mut app = agents_tab(snapshot);
    insta::assert_snapshot!("agents_without_sessions", screen(&mut app, 60, 16));
}

#[test]
fn e_edits_the_agent_on_its_row_and_in_its_detail_and_n_writes_a_new_one() {
    let edit = || {
        Some(Effect::EditAgent {
            agent: coder_agent(),
        })
    };
    let mut app = app();
    press(&mut app, KeyCode::Char('3'));
    app.refresh(with_agents());
    assert_eq!(press(&mut app, KeyCode::Char('e')), edit());
    assert_eq!(press(&mut app, KeyCode::Char('n')), Some(Effect::AddAgent));
    // On the row of a session, it edits the item, as on the Now tab.
    press(&mut app, KeyCode::Char('j'));
    assert!(matches!(
        press(&mut app, KeyCode::Char('e')),
        Some(Effect::Edit { .. })
    ));

    let mut app = app_with_agent(80, &coder_detail(true));
    assert_eq!(press(&mut app, KeyCode::Char('e')), edit());
    assert_eq!(press(&mut app, KeyCode::Char('n')), None);
}

#[test]
fn a_kept_edit_of_an_agent_comes_back_with_the_draft_it_was_written_in() {
    let mut app = app_with_agent(80, &coder_detail(true));
    let unsent = Unsent::AgentText {
        agent: coder_agent(),
    };
    let kept = Kept {
        text: "as written".to_owned(),
        opened: Some("as opened".to_owned()),
    };
    app.not_sent(
        unsent.clone(),
        kept.clone(),
        &anyhow::anyhow!("the daemon went away"),
        NOW_MS,
    );
    let effect = press(&mut app, KeyCode::Char('e')).unwrap();
    let written = effect.written_in_editor().unwrap();
    assert_eq!(written, unsent);
    assert_eq!(app.unsent.get(&written), Some(&kept));
}

#[test]
fn only_the_principal_of_an_agent_edits_it() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 1_000, define_agent("coder"));
    let own = fixture.founder.key();
    assert!(act::agent_draft(&state, own, &coder_agent()).is_ok());
    let other = PrincipalSigner::from_bytes(&[30; 32]).unwrap().key();
    let error = act::agent_draft(&state, other, &coder_agent()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "only @ada can edit @ada/coder, as its principal"
    );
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
    snapshot.in_view = Some(task_in_view(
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
    let item = Detail::Task(dashboard);
    let blocked = Detail::Task(TaskId::from_bytes([5; 32]));
    // Over the detail beside the list, the wheel scrolls it and leaves the keys with the list.
    // The coder's permission request is selected, beside it the coder's item.
    let parse = app.snapshot.working[0].task;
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
