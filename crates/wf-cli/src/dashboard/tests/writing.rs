//! Dashboard tests: writing a comment while reading the detail, and the text left with esc.

use super::support::*;
use crate::dashboard::app::{App, Effect, Opened, Prompt, Scroll, Unsent, Wheel};
use ratatui::crossterm::event::KeyCode;
use wf_core::id::TaskId;

/// The text the footer's prompt holds, if it is for a comment.
fn comment_text(prompt: Option<&Prompt>) -> Option<&str> {
    let Prompt::Comment { input, .. } = prompt? else {
        return None;
    };
    Some(input.value())
}

#[test]
fn the_wheel_scrolls_the_detail_while_a_comment_is_written_and_a_click_does_nothing() {
    let (mut app, scrolled) = scrolled_item(130);
    screen(&mut app, 130, 24);
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "As line 30 says");
    app.wheel(100, Wheel::Down);
    let Some(Opened {
        scroll: Scroll::At(line),
        ..
    }) = app.on_screen()
    else {
        panic!("the item is not scrolled: {:?}", app.on_screen());
    };
    assert!(line > 2, "the wheel left the item at line {line}");
    app.wheel(100, Wheel::Up);
    assert_eq!(app.on_screen(), Some(scrolled));
    // A click on a tab would leave the prompt: it does nothing.
    let (column, row) = find(&mut app, 130, 24, "Now");
    assert_eq!(app.click(column, row), None);
    assert_eq!(comment_text(app.prompt.as_ref()), Some("As line 30 says"));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Comment {
            item: TaskId::from_bytes([1; 32]).into(),
            text: "As line 30 says".to_owned(),
        })
    );
}

#[test]
fn a_comment_left_with_esc_comes_back_with_up_until_it_is_sent() {
    let (mut app, _) = scrolled_item(130);
    let parse = TaskId::from_bytes([1; 32]);
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "Half a thought");
    press(&mut app, KeyCode::Esc);
    assert!(app.prompt.is_none());
    // The prompt opens empty; up brings the text back, to go on with.
    press(&mut app, KeyCode::Char('c'));
    assert_eq!(comment_text(app.prompt.as_ref()), Some(""));
    press(&mut app, KeyCode::Up);
    type_text(&mut app, ", finished");
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Comment {
            item: parse.into(),
            text: "Half a thought, finished".to_owned(),
        })
    );
    // Sent, it is no longer kept.
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Up);
    assert_eq!(comment_text(app.prompt.as_ref()), Some(""));
}

#[test]
fn a_comment_left_on_one_item_does_not_come_back_on_another() {
    let (mut app, _) = scrolled_item(130);
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "About parsing");
    press(&mut app, KeyCode::Esc);
    // Back to the list, and up to the item before.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('k'));
    assert_ne!(selected_item(&app), Some(TaskId::from_bytes([1; 32])));
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Up);
    assert_eq!(comment_text(app.prompt.as_ref()), Some(""));
}

#[test]
fn a_comment_that_could_not_be_sent_comes_back_with_up() {
    let (mut app, _) = scrolled_item(130);
    let unsent = || Unsent::Comment {
        item: TaskId::from_bytes([1; 32]).into(),
    };
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "A whole thought");
    assert!(press(&mut app, KeyCode::Enter).is_some());
    app.not_sent(
        unsent(),
        "A whole thought".to_owned().into(),
        &anyhow::anyhow!("no answer"),
        NOW_MS,
    );
    let shown = screen(&mut app, 130, 24);
    assert!(
        shown.contains("error: no answer") && shown.contains("  your text is kept: c, then ↑"),
        "{shown}"
    );
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Up);
    assert_eq!(comment_text(app.prompt.as_ref()), Some("A whole thought"));
    // Another one that fails before the first is brought back does not take its place.
    press(&mut app, KeyCode::Esc);
    app.not_sent(
        unsent(),
        "Another".to_owned().into(),
        &anyhow::anyhow!("no answer"),
        NOW_MS,
    );
    press(&mut app, KeyCode::Char('c'));
    press(&mut app, KeyCode::Up);
    assert_eq!(
        comment_text(app.prompt.as_ref()),
        Some("A whole thought\n\nAnother")
    );
    let shown = screen(&mut app, 130, 24);
    assert!(shown.contains("A whole thought↵↵Another"), "{shown}");
}

#[test]
fn why_a_session_is_stopped_is_kept_until_it_stopped() {
    let mut app = app();
    let session = app.snapshot.working[0].id;
    let stop = |app: &mut App| {
        press(app, KeyCode::Char('x'));
        press(app, KeyCode::Up);
        press(app, KeyCode::Enter)
    };
    let with_note = Some(Effect::StopSession {
        session,
        note: Some("wrong branch".to_owned()),
    });
    // The coder's session is on the row of its permission request.
    press(&mut app, KeyCode::Char('x'));
    type_text(&mut app, "wrong branch");
    press(&mut app, KeyCode::Esc);
    assert_eq!(press(&mut app, KeyCode::Char('q')), None);
    assert!(screen(&mut app, 130, 24).contains("quit and drop 1 text?"));
    press(&mut app, KeyCode::Char('n'));
    assert_eq!(stop(&mut app), with_note);
    // Stopping it failed.
    app.not_sent(
        Unsent::StopNote { session },
        "wrong branch".to_owned().into(),
        &anyhow::anyhow!("no answer"),
        NOW_MS,
    );
    assert!(screen(&mut app, 130, 24).contains("your text is kept: x, then ↑"));
    assert_eq!(stop(&mut app), with_note);
}
