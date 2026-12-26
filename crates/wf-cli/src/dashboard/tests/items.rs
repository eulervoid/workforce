//! Dashboard tests: items.

use super::support::*;
use crate::dashboard::app::{
    App, Choice, Effect, Field, NowRow, Opened, Prompt, Scroll, Split, Starter, Status, Tab,
    TaskChange, Wheel,
};
use crate::dashboard::snapshot::Detail;
use crate::theme;
use crate::view::{TaskGroup, TaskSummary, Waiting};
use ratatui::crossterm::event::KeyCode;
use ratatui::style::{Color, Modifier, Style};
use wf_core::graph::Readiness;
use wf_core::id::{HashId, SessionId, TaskId};
use wf_core::item::{Priority, TaskState};
use wf_core::name::AgentName;
use wf_core::shown::ShownState;

#[test]
fn an_empty_list_says_no_items_match_only_while_it_is_filtered() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    let shown = screen(&mut app, 60, 14);
    assert!(shown.contains("no tasks "), "{shown}");
    assert!(!shown.contains("match"), "{shown}");
    press(&mut app, KeyCode::Char('F'));
    let shown = screen(&mut app, 60, 14);
    assert!(shown.contains("no tasks match"), "{shown}");
}

#[test]
fn an_unstaffed_task_says_so_in_its_row_and_has_a_readiness_filter() {
    let mut app = app();
    app.resize(100, 24);
    press(&mut app, KeyCode::Char('2'));
    let mut snapshot = with_items();
    snapshot.items[0].tasks[0].readiness = Some(Readiness::Unstaffed);
    app.refresh(snapshot);
    let row = |app: &mut App| {
        screen(app, 100, 24)
            .lines()
            .find(|line| line.contains("Dashboard"))
            .map(str::to_owned)
    };
    let shown = row(&mut app).unwrap();
    assert!(
        shown.contains('∅') && shown.contains("unstaffed"),
        "{shown}"
    );
    press(&mut app, KeyCode::Char('F'));
    assert_eq!(row(&mut app), None, "not among the ready ones");
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    assert!(row(&mut app).is_some());
    let shown = screen(&mut app, 100, 24);
    assert!(shown.contains("only unstaffed"), "{shown}");
    assert!(!shown.contains("Session subscription"), "{shown}");
}

#[test]
fn a_long_filter_is_cut_so_the_footer_keeps_its_count_and_the_keys() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('/'));
    type_text(&mut app, &"parse the config ".repeat(5));
    press(&mut app, KeyCode::Enter);
    let footer = screen(&mut app, 60, 14).lines().last().unwrap().to_owned();
    assert!(footer.contains("…  0 of 20 ·"), "{footer}");
    assert!(footer.contains("more · ? keys"), "{footer}");
}

#[test]
fn the_items_tab_lists_items_by_state_and_filters_them() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    assert_eq!(
        task_listing(&app).map(|listing| listing.grouping),
        Some(crate::cli::TaskGrouping::State)
    );
    app.refresh(with_items());
    insta::assert_snapshot!("items", screen(&mut app, 60, 14));
    press(&mut app, KeyCode::Char('F'));
    assert_eq!(app.task_groups().len(), 1, "only the ready item");
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    // The words typed are searched for when the snapshot is taken.
    press(&mut app, KeyCode::Char('/'));
    for character in "parse".chars() {
        press(&mut app, KeyCode::Char(character));
        assert!(task_listing(&app).unwrap().search.is_some());
    }
    // How many items pass shows while it is typed, of all the live items.
    let count = app.filter_count().unwrap();
    assert_eq!(count.total, 20);
    assert!(screen(&mut app, 60, 14).contains(&format!("{count}")));
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        task_listing(&app).unwrap().search,
        wf_core::search::Query::parse("parse", wf_core::search::SearchedText::Title)
    );
    // Once enter has left it, the filter stays in the footer where it was typed, with the count.
    let shown = screen(&mut app, 60, 14);
    let footer = shown.lines().last().unwrap();
    assert!(
        footer.starts_with(&format!("\"▐/▌ parse  {count} · ")),
        "{footer}"
    );
    press(&mut app, KeyCode::Esc);
    assert_eq!(task_listing(&app).unwrap().search, None);
    // While typed, the footer says what is searched; `//` searches the full text.
    press(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "parse");
    let footer = screen(&mut app, 80, 14).lines().last().unwrap().to_owned();
    assert!(footer.contains("titles and ids · // full text"), "{footer}");
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "//parse");
    let footer = screen(&mut app, 80, 14).lines().last().unwrap().to_owned();
    assert!(footer.contains(" · full text "), "{footer}");
    assert!(!footer.contains("titles"), "{footer}");
    press(&mut app, KeyCode::Enter);
    assert_eq!(
        task_listing(&app).unwrap().search,
        wf_core::search::Query::parse("parse", wf_core::search::SearchedText::FullText)
    );
    let footer = screen(&mut app, 80, 14).lines().last().unwrap().to_owned();
    assert!(footer.starts_with("\"▐//▌ parse  "), "{footer}");
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('o'));
    assert_eq!(
        task_listing(&app).map(|listing| listing.grouping),
        Some(crate::cli::TaskGrouping::Bundle)
    );
}

#[test]
fn the_items_tab_cycles_its_order_and_shows_it_in_its_title() {
    use crate::cli::TaskOrder;
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    let order = |app: &App| task_listing(app).map(|listing| listing.order);
    assert_eq!(order(&app), Some(TaskOrder::Priority));
    assert!(screen(&mut app, 60, 14).contains("by state · sorted by priority"));
    press(&mut app, KeyCode::Char('O'));
    assert_eq!(order(&app), Some(TaskOrder::Created));
    assert!(screen(&mut app, 60, 14).contains("sorted by creation"));
    press(&mut app, KeyCode::Char('O'));
    assert_eq!(order(&app), Some(TaskOrder::Merged));
    assert!(screen(&mut app, 60, 14).contains("sorted by merge"));
    press(&mut app, KeyCode::Char('O'));
    assert_eq!(order(&app), Some(TaskOrder::State));
    assert!(screen(&mut app, 60, 14).contains("sorted by state"));
    press(&mut app, KeyCode::Char('O'));
    assert_eq!(order(&app), Some(TaskOrder::Priority));
}

#[test]
fn an_item_row_shows_its_priority_in_the_style_of_wf_item_list() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    let text = screen(&mut app, 60, 14);
    let (y, line) = text
        .lines()
        .enumerate()
        .find(|(_, line)| line.contains("Parse config lazily"))
        .unwrap();
    let column = |text: &str| u16::try_from(line[1..line.find(text).unwrap()].chars().count());
    let y = u16::try_from(y).unwrap();
    let look = |style: Style| (style.fg, style.add_modifier);
    let priority = Drawn::of(&mut app, 60, 14).style_at(column("P0").unwrap(), y);
    let p0 = Style::from(theme::priority(Priority::P0));
    assert_eq!(look(priority), look(p0));
    let steps = Drawn::of(&mut app, 60, 14).style_at(column("2/5").unwrap(), y);
    assert_eq!(look(steps), (Some(Color::Reset), Modifier::DIM));
}

#[test]
fn an_item_opens_on_its_detail_and_enter_goes_on_to_its_session() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Enter);
    let parse = TaskId::from_bytes([1; 32]);
    assert_eq!(app.wanted().detail, Some(Detail::Task(parse)));
    let coder = SessionId::from_bytes([11; 32]);
    let mut snapshot = with_items();
    snapshot.in_view = Some(task_in_view(
        parse,
        "◐ #aeaqca (active) Parse config lazily\n".to_owned(),
        Some(coder),
    ));
    app.refresh(snapshot);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Session(coder)));
    // Its tab keeps its own details: the Now tab is as it was.
    press(&mut app, KeyCode::Char('1'));
    assert_eq!(app.wanted().detail, None);
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.wanted().detail, None);
}

#[test]
fn a_move_of_the_selection_takes_in_only_the_new_detail() {
    let mut app = app();
    app.resize(130, 24);
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    press(&mut app, KeyCode::Char('j'));
    let subscription = TaskId::from_bytes([5; 32]);
    assert_eq!(app.wanted().detail, Some(Detail::Task(subscription)));
    let in_view = task_in_view(
        subscription,
        "#aukcuq Session subscription\n".to_owned(),
        None,
    );
    app.refresh_detail(Some(in_view));
    let shown = screen(&mut app, 130, 24);
    assert!(shown.contains("│ #aukcuq Session subscription"), "{shown}");
    for title in ["Dashboard", "Parse config lazily"] {
        assert!(shown.contains(title), "the list stays: {shown}");
    }
    assert_eq!(app.wanted().detail, Some(Detail::Task(subscription)));
    // So do the other tabs.
    press(&mut app, KeyCode::Char('1'));
    let shown = screen(&mut app, 130, 24);
    for kept in ["rm -rf target", "Watch", "reviewer"] {
        assert!(shown.contains(kept), "{shown}");
    }
}

#[test]
fn going_back_to_the_list_keeps_the_item_where_it_was_scrolled_to() {
    let (mut app, scrolled) = scrolled_item(130);
    press(&mut app, KeyCode::Char('h'));
    assert!(app.list_has_keys());
    assert_eq!(app.on_screen(), Some(scrolled.clone()));
    press(&mut app, KeyCode::Char('l'));
    assert!(!app.list_has_keys());
    assert_eq!(app.on_screen(), Some(scrolled.clone()));
    // Away from the item and back, it starts at its top.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('j'));
    let at_top = Opened {
        scroll: Scroll::At(0),
        ..scrolled
    };
    assert_eq!(app.on_screen(), Some(at_top.clone()));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.on_screen(), Some(at_top));
}

#[test]
fn in_a_narrow_window_the_list_comes_back_to_the_item_where_it_was() {
    let (mut app, scrolled) = scrolled_item(60);
    press(&mut app, KeyCode::Left);
    assert!(app.list_has_keys());
    assert_eq!(app.on_screen(), None);
    assert_eq!(app.path(), Vec::new());
    press(&mut app, KeyCode::Right);
    assert_eq!(app.on_screen(), Some(scrolled.clone()));
    // Away from the item and back, it starts at its top.
    press(&mut app, KeyCode::Char('h'));
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(
        app.on_screen(),
        Some(Opened {
            scroll: Scroll::At(0),
            ..scrolled
        })
    );
}

#[test]
fn with_one_pane_the_list_comes_back_to_the_item_where_it_was() {
    let (mut app, scrolled) = scrolled_item(130);
    press(&mut app, KeyCode::Char('L'));
    assert_eq!(app.split, Split::One);
    press(&mut app, KeyCode::Char('h'));
    assert!(app.list_has_keys());
    assert_eq!(app.on_screen(), None);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.on_screen(), Some(scrolled));
}

#[test]
fn going_back_from_a_session_opened_on_an_item_leaves_the_item_as_it_was() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    let parse = TaskId::from_bytes([1; 32]);
    let coder = SessionId::from_bytes([11; 32]);
    let mut snapshot = with_items();
    snapshot.in_view = Some(task_in_view(
        parse,
        (1..=40)
            .map(|line| format!("line {line}\n"))
            .collect::<String>(),
        Some(coder),
    ));
    app.refresh(snapshot);
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.path(), [Detail::Task(parse), Detail::Session(coder)]);
    press(&mut app, KeyCode::Esc);
    assert!(!app.list_has_keys());
    assert_eq!(
        app.on_screen(),
        Some(Opened {
            detail: Detail::Task(parse),
            scroll: Scroll::At(1),
            tables: Default::default(),
        })
    );
}

#[test]
fn item_keys_act_on_the_selected_item() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    let dashboard = TaskId::from_bytes([4; 32]);
    assert_eq!(
        press(&mut app, KeyCode::Char('s')),
        Some(Effect::ChooseStart { item: dashboard })
    );
    app.ask(Prompt::Choose(Choice::Start {
        item: dashboard,
        starters: vec![
            Starter::Agent(AgentName::new("coder").unwrap()),
            Starter::Agent(AgentName::new("reviewer").unwrap()),
        ],
        index: 0,
    }));
    insta::assert_snapshot!("choose_agent", screen(&mut app, 60, 12));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::StartSession {
            item: dashboard,
            agent: AgentName::new("reviewer").unwrap()
        })
    );
    assert_eq!(
        press(&mut app, KeyCode::Char('m')),
        Some(Effect::Edit {
            items: vec![dashboard],
            field: Field::State
        })
    );
    app.ask(Prompt::Choose(Choice::State {
        items: vec![dashboard],
        states: vec![TaskState::Draft, TaskState::Done, TaskState::Cancelled],
        index: 0,
    }));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Change {
            items: vec![dashboard],
            change: TaskChange::Move(TaskState::Done)
        })
    );
    app.ask(Prompt::Choose(Choice::Start {
        item: dashboard,
        starters: vec![
            Starter::Dispatcher,
            Starter::Agent(AgentName::new("coder").unwrap()),
        ],
        index: 0,
    }));
    insta::assert_snapshot!("choose_release", screen(&mut app, 60, 12));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Change {
            items: vec![dashboard],
            change: TaskChange::Move(TaskState::Open)
        }),
        "s enter releases a draft"
    );
    assert_eq!(press(&mut app, KeyCode::Char('c')), None);
    for character in "Start with the Now tab".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Comment {
            item: dashboard.into(),
            text: "Start with the Now tab".to_owned()
        })
    );
    assert_eq!(
        press(&mut app, KeyCode::Char('e')),
        Some(Effect::Edit {
            items: vec![dashboard],
            field: Field::Text
        })
    );
    // An item has no session to stop.
    assert_eq!(press(&mut app, KeyCode::Char('x')), None);
    assert!(app.prompt.is_none());
}

#[test]
fn a_session_is_stopped_with_a_reason_that_may_stay_empty() {
    let mut app = app();
    let coder = SessionId::from_bytes([11; 32]);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.now.selection.get(), Some(&NowRow::Session(coder)));
    assert_eq!(press(&mut app, KeyCode::Char('x')), None);
    insta::assert_snapshot!("stop", screen(&mut app, 60, 6));
    assert_eq!(press(&mut app, KeyCode::Esc), None);
    assert!(app.prompt.is_none());
    press(&mut app, KeyCode::Char('x'));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::StopSession {
            session: coder,
            note: None
        })
    );
    press(&mut app, KeyCode::Char('x'));
    for character in "wrong crate".chars() {
        assert_eq!(press(&mut app, KeyCode::Char(character)), None);
    }
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::StopSession {
            session: coder,
            note: Some("wrong crate".to_owned())
        })
    );
}

#[test]
fn the_keys_show_on_a_question_mark() {
    let mut app = app();
    press(&mut app, KeyCode::Char('?'));
    assert!(matches!(app.prompt, Some(Prompt::Keys { .. })));
    // A narrow window has them in one column, from the top.
    insta::assert_snapshot!("keys", screen(&mut app, 60, 18));
    // Any key that does not scroll closes it, and does nothing else.
    assert_eq!(press(&mut app, KeyCode::Char('2')), None);
    assert!(app.prompt.is_none());
    assert_eq!(app.tab, Tab::Now);
    for close in [KeyCode::Esc, KeyCode::Char('?'), KeyCode::Char('q')] {
        press(&mut app, KeyCode::Char('?'));
        assert_eq!(press(&mut app, close), None);
        assert!(app.prompt.is_none());
    }
}

#[test]
fn the_keys_scroll_down_to_the_last_section_and_open_at_the_top() {
    let mut app = app();
    press(&mut app, KeyCode::Char('?'));
    let shows = |app: &mut App, text: &str| screen(app, 60, 18).contains(text);
    assert!(shows(&mut app, " general "));
    assert!(!shows(&mut app, " diff "));
    // The keys that scroll a text scroll them, and leave them open.
    press(&mut app, KeyCode::Char('G'));
    assert!(matches!(app.prompt, Some(Prompt::Keys { .. })));
    assert!(shows(&mut app, " diff "));
    assert!(shows(&mut app, " 100% "));
    // Up from the end, not from past it.
    press(&mut app, KeyCode::Char('k'));
    assert!(!shows(&mut app, " 100% "));
    press(&mut app, KeyCode::Char('g'));
    assert!(shows(&mut app, " general "));
    for _ in 0..20 {
        press(&mut app, KeyCode::PageDown);
    }
    assert!(shows(&mut app, " diff "));
    // So does the wheel, wherever it is.
    for _ in 0..40 {
        app.wheel(10, Wheel::Up);
    }
    assert!(shows(&mut app, " general "));
    for _ in 0..40 {
        app.wheel(10, Wheel::Down);
    }
    assert!(shows(&mut app, " diff "));
    // Opened again, they are at the top.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('?'));
    assert!(shows(&mut app, " general "));
    assert!(!shows(&mut app, " diff "));
}

#[test]
fn the_keys_show_in_sections_in_order_general_at_the_top_left() {
    /// The titles of the sections, by the column and the row they are in.
    fn sections(app: &mut App, width: u16) -> Vec<String> {
        press(app, KeyCode::Char('?'));
        let drawn = Drawn::of(app, width, 90);
        press(app, KeyCode::Esc);
        let titles = [
            "general",
            "task list",
            "selected bundle",
            "task view",
            "selected item",
            "now",
            "transcript",
            "diff",
        ];
        let mut found: Vec<(usize, usize, String)> = Vec::new();
        for (row, line) in drawn.lines().iter().enumerate() {
            for title in titles {
                let mut start = 0;
                while let Some(at) = line[start..].find(&format!(" {title}  ")) {
                    let before = &line[..start + at];
                    // A title starts a column, where a key's words do not.
                    if before.ends_with([' ', '│']) {
                        found.push((before.chars().count(), row, title.to_owned()));
                    }
                    start += at + 1;
                }
            }
        }
        found.sort();
        found.into_iter().map(|(_, _, title)| title).collect()
    }
    let expected = [
        "general",
        "task list",
        "selected bundle",
        "task view",
        "selected item",
        "now",
        "transcript",
        "diff",
    ];
    // The same wherever the keys are, in one column and in two.
    for width in [60, 180] {
        let mut app = app();
        assert_eq!(sections(&mut app, width), expected);
        press(&mut app, KeyCode::Char('2'));
        app.refresh(with_items());
        press(&mut app, KeyCode::Enter);
        assert_eq!(sections(&mut app, width), expected);
        assert_eq!(sections(&mut diff_app(), width), expected);
    }
    // A wide window has them in two columns about as tall, and scrolls them together.
    let mut app = self::app();
    press(&mut app, KeyCode::Char('?'));
    insta::assert_snapshot!("keys_in_columns", screen(&mut app, 120, 30));
    press(&mut app, KeyCode::Char('G'));
    insta::assert_snapshot!("keys_in_columns_end", screen(&mut app, 120, 30));
}

/// The Tasks tab of [`with_items`]: `Dashboard`, `Session subscription`, `Parse config lazily`.
fn items_app() -> (App, [TaskId; 3]) {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    let rows = [4, 5, 1].map(|seed| TaskId::from_bytes([seed; 32]));
    (app, rows)
}

fn marked(app: &App) -> Vec<TaskId> {
    app.marked_tasks()
}

#[test]
fn space_marks_the_item_under_the_cursor_and_the_cursor_then_moves_without_marking() {
    let (mut app, [dashboard, subscription, parse]) = items_app();
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(marked(&app), [dashboard]);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(marked(&app), [dashboard], "j moves without marking");
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(marked(&app), [dashboard, parse]);
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(marked(&app), [parse], "space unmarks");
    // The detail beside the list stays the item under the cursor.
    app.resize(130, 24);
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(app.wanted().detail, Some(Detail::Task(subscription)));
    // The last mark removed ends the mode: esc clears the filter again.
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char(' '));
    assert!(marked(&app).is_empty());
}

#[test]
fn shift_arrows_and_j_k_mark_every_item_they_pass_over() {
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    let (mut app, [dashboard, subscription, parse]) = items_app();
    app.key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
    assert_eq!(marked(&app), [dashboard, subscription]);
    assert_eq!(selected_item(&app), Some(subscription));
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(marked(&app), [dashboard, subscription, parse]);
    press(&mut app, KeyCode::Esc);
    assert!(marked(&app).is_empty());
    app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
    assert_eq!(marked(&app), [subscription, parse]);
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(marked(&app), [parse], "space unmarks what shift ↑ marked");
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(marked(&app), [dashboard, subscription, parse]);
    // Shift ←/→ still step the split.
    app.resize(130, 24);
    app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    assert_eq!(app.split, Split::One);
}

#[test]
fn going_back_with_shift_unmarks_what_the_run_marked_as_in_a_text_editor() {
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    let (mut app, [dashboard, subscription, parse]) = items_app();
    let shift = |app: &mut App, code| {
        app.key(KeyEvent::new(code, KeyModifiers::SHIFT));
    };
    shift(&mut app, KeyCode::Down);
    shift(&mut app, KeyCode::Down);
    assert_eq!(marked(&app), [dashboard, subscription, parse]);
    shift(&mut app, KeyCode::Up);
    assert_eq!(
        marked(&app),
        [dashboard, subscription],
        "shift ↑ shrinks the run"
    );
    press(&mut app, KeyCode::Char('K'));
    assert_eq!(marked(&app), [dashboard], "back at where it started");

    // A run started after other keys keeps what was marked before it, and can pass back over
    // where it started.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('k'));
    shift(&mut app, KeyCode::Up);
    assert_eq!(marked(&app), [dashboard, subscription, parse]);
    shift(&mut app, KeyCode::Down);
    shift(&mut app, KeyCode::Down);
    assert_eq!(
        marked(&app),
        [subscription, parse],
        "parse was marked before the run"
    );
    assert_eq!(selected_item(&app), Some(parse));
}

#[test]
fn esc_ends_the_marks_before_it_clears_the_filter() {
    let (mut app, [dashboard, ..]) = items_app();
    press(&mut app, KeyCode::Char('/'));
    type_text(&mut app, "dash");
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Char(' '));
    assert_eq!(marked(&app), [dashboard]);
    press(&mut app, KeyCode::Esc);
    assert!(marked(&app).is_empty());
    assert_eq!(app.items.filter, "dash");
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.items.filter, "");
}

#[test]
fn marks_stay_on_their_items_across_a_refresh_and_go_with_an_item_that_leaves_the_list() {
    let (mut app, [dashboard, subscription, parse]) = items_app();
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char(' '));
    // A move sends the dashboard to another group, after the others.
    let mut moved = with_items();
    let row = moved.items[0].tasks.remove(0);
    moved.items[1].tasks.push(row);
    app.refresh(moved);
    assert_eq!(marked(&app), [parse, dashboard]);
    // Only the ready dashboard is left by `F`: the parse item is unmarked, and stays so once
    // it is listed again.
    press(&mut app, KeyCode::Char('F'));
    assert_eq!(marked(&app), [dashboard]);
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('F'));
    assert!(
        marked(&app).is_empty(),
        "the blocked ones hid the dashboard"
    );
    // An item gone from the snapshot, as one archived or filtered out, is unmarked.
    app.refresh(with_items());
    press(&mut app, KeyCode::Char('g'));
    press(&mut app, KeyCode::Char('J'));
    let mut gone = with_items();
    gone.items[0].tasks.remove(0);
    app.refresh(gone);
    assert_eq!(marked(&app), [subscription]);
    assert_eq!(app.items.marked.len(), 1);
}

#[test]
fn marked_rows_show_as_selected_the_cursor_on_the_dimmed_accent_and_the_count_in_the_header() {
    let (mut app, _) = items_app();
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char(' '));
    press(&mut app, KeyCode::Char('k'));
    let drawn = Drawn::of(&mut app, 60, 14);
    let text = drawn.lines().join("\n");
    assert!(text.contains("2 marked"), "{text}");
    let row = |title: &str| {
        let lines = drawn.lines();
        let y = lines.iter().position(|line| line.contains(title)).unwrap();
        (lines[y].clone(), u16::try_from(y).unwrap())
    };
    let style = |x: u16, title: &str| {
        let (_, y) = row(title);
        drawn.style_at(x, y)
    };
    assert_eq!(style(10, "Dashboard").bg, Some(accent()));
    assert_eq!(style(10, "Parse config lazily").bg, Some(accent()));
    // The cursor's bar is wider than the marked rows', on the dimmed accent.
    let (cursor, _) = row("Session subscription");
    assert!(cursor.starts_with('▌'), "{cursor:?}");
    assert!(row("Dashboard").0.starts_with('▎'));
    assert_eq!(style(10, "Session subscription").bg, Some(accent_dimmed()));
}

#[test]
fn keys_that_act_on_one_item_refuse_while_items_are_marked_and_navigation_still_opens() {
    let (mut app, [dashboard, subscription, _]) = items_app();
    press(&mut app, KeyCode::Char(' '));
    for key in ['e', 'c', 's', 'w', 'D', 'r', 'R', 'v', 'x'] {
        assert_eq!(press(&mut app, KeyCode::Char(key)), None, "{key}");
        assert!(app.prompt.is_none(), "{key}");
        let Some(Status::ActionFailed { error, .. }) = &app.status else {
            panic!("{key} says nothing: {:?}", app.status);
        };
        assert!(error.starts_with(&format!("{key} ")), "{error}");
        assert!(error.ends_with("one task; esc clears the marks") || error.contains("$EDITOR"));
    }
    press(&mut app, KeyCode::Char('e'));
    assert!(screen(&mut app, 60, 14).contains("e edits one task; esc clears the marks"));
    // The keys that change items change the marked ones.
    assert_eq!(
        press(&mut app, KeyCode::Char('m')),
        Some(Effect::Edit {
            items: vec![dashboard],
            field: Field::State
        })
    );
    assert_eq!(
        press(&mut app, KeyCode::Char('E')),
        Some(Effect::ChooseField {
            items: vec![dashboard]
        })
    );
    // The cursor opens the item under it, marked or not.
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Task(subscription)));
    assert_eq!(app.marked_tasks(), [dashboard]);
    // Without marks, they act again.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Esc);
    assert_eq!(
        press(&mut app, KeyCode::Char('s')),
        Some(Effect::ChooseStart { item: subscription })
    );
}

#[test]
fn the_hints_show_the_keys_of_the_marks_while_items_are_marked() {
    let (mut app, _) = items_app();
    let before = footer(&mut app, 100);
    assert!(!before.contains("unmark"), "{before}");
    press(&mut app, KeyCode::Char(' '));
    let marking = footer(&mut app, 100);
    assert!(
        marking.contains(
            "space mark · J/K mark over · m move · p priority · E edit · A archive · esc unmark"
        ),
        "{marking}"
    );
    // A click on a hint presses its key.
    let (column, row) = find(&mut app, 100, 14, "esc unmark");
    app.click(column, row);
    assert!(app.marked_tasks().is_empty());
}

#[test]
fn n_writes_a_new_item_from_a_list_but_not_from_a_detail() {
    let mut app = app();
    assert_eq!(
        press(&mut app, KeyCode::Char('n')),
        Some(Effect::AddTask { bundle: None })
    );
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_items());
    assert_eq!(
        press(&mut app, KeyCode::Char('n')),
        Some(Effect::AddTask { bundle: None })
    );
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Enter);
    assert!(app.wanted().detail.is_some());
    assert_eq!(press(&mut app, KeyCode::Char('n')), None);
}

#[test]
fn an_item_row_shows_an_open_blocker_and_open_change_requests_in_place_of_its_state() {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    let mut snapshot = snapshot();
    snapshot.items = vec![
        TaskGroup {
            group: "active".to_owned(),
            tasks: vec![
                TaskSummary {
                    waiting: Some(Waiting::Blocker),
                    ..item_row(1, "Parse config lazily", ShownState::Active)
                },
                item_row(2, "Cache the policy", ShownState::Active),
            ],
        },
        TaskGroup {
            group: "review".to_owned(),
            tasks: vec![
                TaskSummary {
                    waiting: Some(Waiting::ChangeRequests),
                    ..item_row(3, "Session subscription", ShownState::Review)
                },
                item_row(4, "Dashboard", ShownState::Review),
            ],
        },
    ];
    app.refresh(snapshot);
    insta::assert_snapshot!("items_waiting", screen(&mut app, 60, 18));
    let drawn = Drawn::of(&mut app, 60, 18);
    // The selected row is bold, so only the color tells.
    let look = |style: Style| style.fg;
    let icon_of = |title: &str| {
        let (x, y) = drawn.find(title);
        // The icon, a space and the id of six characters with its `#` come before the title.
        (drawn.symbol_at(x - 10, y), look(drawn.style_at(x - 10, y)))
    };
    assert_eq!(
        icon_of("Parse config lazily"),
        ("⧗", look(Style::from(theme::attention())))
    );
    assert_eq!(
        icon_of("Session subscription"),
        ("△", look(Style::from(theme::warning())))
    );
    assert_eq!(
        icon_of("Cache the policy"),
        ("◐", look(Style::from(theme::state(ShownState::Active))))
    );
}

#[test]
fn s_on_a_blocked_task_says_so_and_offers_a_blocked_draft_only_for_release() {
    use crate::dashboard::act;
    use wf_core::testing::{Fixture, create, depends_on, moved};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let first: TaskId = fixture
        .apply(&mut state, 0, 1_000, create("Pick a hash"))
        .id()
        .into();
    let task: TaskId = fixture
        .apply(&mut state, 0, 1_001, create("Sync feeds"))
        .id()
        .into();
    fixture.apply(&mut state, 0, 1_002, depends_on(task, first));
    let (device, principal) = (fixture.devices[0].key(), fixture.founder.key());

    let refused = act::starters(&state, device, principal, task).unwrap_err();
    assert_eq!(
        refused.to_string(),
        format!(
            "#{} is blocked: it depends on #{} (open), which is not done",
            task.short(),
            first.short()
        )
    );

    fixture.apply(&mut state, 0, 1_003, moved(task, TaskState::Draft));
    assert_eq!(
        act::starters(&state, device, principal, task).unwrap(),
        Choice::Start {
            item: task,
            starters: vec![Starter::Dispatcher],
            index: 0,
        }
    );
}
