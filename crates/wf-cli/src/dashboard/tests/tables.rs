//! Dashboard tests: tables wider than the view, scrolled sideways.

use super::support::Drawn;
use super::support::*;
use crate::dashboard::app::{App, Effect, Sideways};
use crate::dashboard::snapshot::Detail;
use crate::markdown::{WideTables, render};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::json;
use wf_core::id::TaskId;

const WIDTH: u16 = 60;

/// Two tables wider than the view and one that fits it. `#aeaqca` is an item.
const TABLES: &str = "\
Before the tables, a line of text that is wider than the view and so takes two rows.

| first | what it is about | where it links to | the end |
|---|---|---|---|
| one | alpha beta gamma delta | see #aeaqca for more | last one |
| two | epsilon zeta eta theta | nothing here | last two |

Between.

| second | what it is about | where it goes from there | the finish |
|---|---|---|---|
| three | iota kappa lambda mu nu | nowhere at all | last three |

| fits | view |
|---|---|
| yes | small |

After the tables.";

/// The item `#spans` open, with `text` as its rendered body.
fn app_with(text: &str) -> App {
    let mut app = app_with_links();
    screen(&mut app, WIDTH, 40);
    let mut snapshot = with_links();
    let width = usize::from(app.detail_width());
    let text = render(text, Some(width), "  ", WideTables::Unwrapped);
    snapshot.in_view = Some(item_in_view(TaskId::from_bytes([2; 32]), text, None));
    app.refresh(snapshot);
    screen(&mut app, WIDTH, 40);
    app
}

fn lines(app: &mut App) -> Vec<String> {
    Drawn::of(app, WIDTH, 40).lines()
}

/// The line of the screen with `text`, without the spaces at its end.
fn line_with(app: &mut App, text: &str) -> String {
    let lines = lines(app);
    lines
        .iter()
        .find(|line| line.contains(text))
        .unwrap_or_else(|| panic!("{text:?} is not on screen: {lines:#?}"))
        .trim_end()
        .to_owned()
}

/// Turns the horizontal wheel over `text` until the table there goes no further.
fn wheel_to_the_end(app: &mut App, text: &str, towards: Sideways) {
    let (column, row) = find(app, WIDTH, 40, text);
    while app.wheel_sideways(column, row, towards) {
        screen(app, WIDTH, 40);
    }
}

fn control(app: &mut App, key: char) {
    app.key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL));
}

#[test]
fn a_wide_table_keeps_its_rows_on_a_line_each_and_the_wheel_over_it_scrolls_it_alone() {
    let mut app = app_with(TABLES);
    let before = lines(&mut app);
    let (_, row) = find(&mut app, WIDTH, 40, "one   │");
    let row = usize::from(row);
    // Header, rule and rows on consecutive lines, cut off at the edge and marked there.
    assert!(before[row - 2].starts_with("   first │ what it is about"));
    assert!(before[row - 1].starts_with("   ──────┼──"));
    assert!(before[row + 1].starts_with("   two   │ epsilon"));
    for line in &before[row - 2..=row + 1] {
        assert!(line.ends_with('›') && !line.contains('‹'), "{line:?}");
    }
    assert!(!before.join("").contains("last one"));

    let (column, _) = find(&mut app, WIDTH, 40, "alpha");
    assert!(app.wheel_sideways(column, row as u16, Sideways::Right));
    let scrolled = lines(&mut app);
    assert!(
        scrolled[row].starts_with("  ‹  │ alpha beta"),
        "{scrolled:#?}"
    );
    assert!(scrolled[row].ends_with('›'), "{scrolled:#?}");
    // All else stays where it was, the other table too.
    for (index, (now, then)) in scrolled.iter().zip(&before).enumerate() {
        if !(row - 2..=row + 1).contains(&index) {
            assert_eq!(now, then);
        }
    }

    wheel_to_the_end(&mut app, "alpha", Sideways::Right);
    let end = line_with(&mut app, "last one");
    assert!(
        end.starts_with("  ‹") && end.ends_with("last one"),
        "{end:?}"
    );
    // Back at once from the end, and up to the start.
    wheel_to_the_end(&mut app, "last one", Sideways::Left);
    assert_eq!(lines(&mut app), before);
}

#[test]
fn the_horizontal_wheel_does_nothing_off_a_wide_table() {
    let mut app = app_with(TABLES);
    let before = lines(&mut app);
    for text in ["Between.", "yes  │", "After the"] {
        let (column, row) = find(&mut app, WIDTH, 40, text);
        assert!(!app.wheel_sideways(column, row, Sideways::Right), "{text}");
    }
    assert_eq!(lines(&mut app), before);
}

#[test]
fn ctrl_l_and_ctrl_h_scroll_the_first_wide_table_on_screen_and_h_still_goes_back() {
    let mut app = app_with(TABLES);
    let before = lines(&mut app);
    control(&mut app, 'l');
    let scrolled = lines(&mut app);
    let moved: Vec<&String> = before
        .iter()
        .zip(&scrolled)
        .filter(|(then, now)| then != now)
        .map(|(then, _)| then)
        .collect();
    assert_eq!(moved.len(), 4, "{scrolled:#?}");
    assert!(moved[0].contains("first"));
    control(&mut app, 'h');
    assert_eq!(lines(&mut app), before);

    // With the first scrolled off the top, the keys go to the second.
    let short = |app: &mut App| Drawn::of(app, WIDTH, 16).lines().join("\n");
    short(&mut app);
    while short(&mut app).contains("two   │") {
        press(&mut app, KeyCode::Char('j'));
    }
    assert!(short(&mut app).contains("three  │"));
    control(&mut app, 'l');
    assert!(!short(&mut app).contains("three  │"));

    let spans = Detail::Item(TaskId::from_bytes([2; 32]));
    assert_eq!(app.wanted().detail, Some(spans));
    press(&mut app, KeyCode::Char('h'));
    assert_eq!(app.wanted().detail, None);
}

/// A table whose link to an item is at the right edge of the view.
const LINKED: &str = "\
| first | what it is about | where it links to | the end |
|---|---|---|---|
| one | alpha beta gamma delta epsilon zeta | see #aeaqca for more | last one |";

#[test]
fn a_link_in_a_table_opens_where_it_shows_also_scrolled_and_cut_off() {
    let parse = Detail::Item(TaskId::from_bytes([1; 32]));
    let mut app = app_with(LINKED);
    // The edge of the view cuts the id off: it is still the link it is in the whole row.
    let row = line_with(&mut app, "alpha");
    assert!(
        row.contains("see #aeaq") && !row.contains("#aeaqca"),
        "{row}"
    );
    let (column, row) = find(&mut app, WIDTH, 40, "see #aeaq");
    app.click(column + 5, row);
    assert_eq!(app.wanted().detail, Some(parse.clone()));

    let mut app = app_with(LINKED);
    control(&mut app, 'l');
    let (column, row) = find(&mut app, WIDTH, 40, "#aeaqca");
    app.click(column + 6, row);
    assert_eq!(app.wanted().detail, Some(parse));
    // The cell after it is no link.
    let mut app = app_with(LINKED);
    control(&mut app, 'l');
    let (column, row) = find(&mut app, WIDTH, 40, "#aeaqca");
    app.click(column + 7, row);
    assert_eq!(
        app.wanted().detail,
        Some(Detail::Item(TaskId::from_bytes([2; 32])))
    );
}

#[test]
fn a_selection_in_a_scrolled_table_copies_what_shows_and_stays_on_its_text() {
    let mut app = app_with(TABLES);
    let (column, row) = find(&mut app, WIDTH, 40, "beta");
    assert!(app.wheel_sideways(column, row, Sideways::Right));
    let (column, row) = find(&mut app, WIDTH, 40, "beta");
    app.press(column, row);
    app.drag(column + 3, row);
    screen(&mut app, WIDTH, 40);
    assert_eq!(app.release(), Some(Effect::Copy("beta".to_owned())));

    // Scrolled further, the highlight goes along with the text.
    assert!(app.wheel_sideways(column, row, Sideways::Right));
    let drawn = Drawn::of(&mut app, WIDTH, 40);
    let (moved, _) = drawn.find("beta");
    assert_eq!(moved, column - 4);
    assert_eq!(drawn.bg_at(moved, row), Some(accent_dimmed()));
    assert_eq!(drawn.bg_at(moved + 3, row), Some(accent_dimmed()));
    assert_ne!(drawn.bg_at(moved + 4, row), Some(accent_dimmed()));

    // Over several rows it takes those as shown, without the marks at the edges.
    let (_, below) = drawn.find("zeta");
    app.press(1, row);
    app.drag(WIDTH - 1, below);
    let shown = lines(&mut app);
    let row_text = |row: u16| {
        shown[usize::from(row)]
            .trim_end_matches('›')
            .replace('‹', " ")[1..]
            .trim_end()
            .to_owned()
    };
    assert_eq!(
        app.release(),
        Some(Effect::Copy(format!(
            "{}\n{}",
            row_text(row),
            row_text(below)
        )))
    );
}

#[test]
fn a_wide_character_cut_in_half_leaves_the_columns_in_line() {
    let mut app = app_with(&format!(
        "| a | b |\n|---|---|\n| {} | end |\n| {} | end |",
        "日本語".repeat(20),
        "x".repeat(121)
    ));
    // The end is an odd number of columns in, so the first character is half out of the view.
    wheel_to_the_end(&mut app, "xxx", Sideways::Right);
    let drawn = Drawn::of(&mut app, WIDTH, 40);
    let (column, row) = drawn.find("xxx");
    let wide = row - 1;
    assert_eq!(drawn.symbol_at(column, wide), " ");
    assert_eq!(drawn.symbol_at(column + 1, wide), "日");
    let bar = (0..WIDTH).find(|x| drawn.symbol_at(*x, row) == "│");
    assert!(bar.is_some());
    assert_eq!((0..WIDTH).find(|x| drawn.symbol_at(*x, wide) == "│"), bar);

    // Some notches back the last character is half out as well, and the marks stay in line.
    for _ in 0..4 {
        assert!(app.wheel_sideways(column, row, Sideways::Left));
        screen(&mut app, WIDTH, 40);
    }
    let drawn = Drawn::of(&mut app, WIDTH, 40);
    assert_eq!(drawn.symbol_at(column, wide), " ");
    assert_eq!(drawn.symbol_at(WIDTH - 2, wide), " ");
    for row in [wide, row] {
        assert_eq!(drawn.symbol_at(column - 1, row), "‹");
        assert_eq!(drawn.symbol_at(WIDTH - 1, row), "›");
    }
}

#[test]
fn a_wide_table_an_agent_writes_scrolls_in_its_transcript_and_keeps_its_place() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    let mut entries = coder_transcript();
    let said = |seconds, text: &str| {
        update(
            seconds,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        )
    };
    let table = TABLES.split("\n\n").nth(1).unwrap();
    entries.push(said(5, table));
    app.transcribed(coder.id, &entries);
    open_through_item(&mut app, coder.id);
    let mut snapshot = with_links();
    snapshot.in_view = Some(session_in_view(coder.clone()));
    app.refresh(snapshot);

    let row = line_with(&mut app, "one   │");
    assert!(row.ends_with('›'), "{row:?}");
    wheel_to_the_end(&mut app, "alpha", Sideways::Right);
    let end = line_with(&mut app, "last one");
    assert!(end.contains('‹') && end.ends_with("last one"), "{end:?}");
    // Once the agent has written more, the table is a finished block, scrolled as it was.
    app.transcribed(coder.id, &[said(6, "\n\nThat is all.\n\n")]);
    assert!(screen(&mut app, WIDTH, 40).contains("That is all."));
    assert_eq!(line_with(&mut app, "last one"), end);
    let (column, row) = find(&mut app, WIDTH, 40, "#aeaqca");
    app.click(column, row);
    assert_eq!(
        app.wanted().detail,
        Some(Detail::Item(TaskId::from_bytes([1; 32])))
    );
}
