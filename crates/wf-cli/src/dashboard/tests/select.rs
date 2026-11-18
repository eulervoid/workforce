//! Dashboard tests: selecting text with a drag, and copying it.

use super::support::Drawn;
use super::support::*;
use crate::dashboard::app::{App, Effect};
use crate::dashboard::snapshot::Detail;
use ratatui::crossterm::event::KeyCode;
use wf_core::id::{HashId, ItemId};

/// The app with an item open whose comment is indented under its time and wraps.
fn app_with_comment() -> App {
    let mut app = app();
    let id = ItemId::from_bytes([2; 32]);
    app.open_item(id);
    let mut snapshot = snapshot();
    snapshot.in_view = Some(item_in_view(
        id,
        format!(
            "◐ #{} (task:active) Copy a path\n\n  07:00  @ada · commented\n         The file is crates/wf-cli/src/dashboard/app/mouse.rs, where the drag goes.\n",
            id.short()
        ),
        None,
    ));
    app.refresh(snapshot);
    app
}

/// Presses the left button at `from`, drags it to `to` and lets go, drawing between as the
/// dashboard does.
fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) -> Option<Effect> {
    app.press(from.0, from.1);
    app.drag(to.0, to.1);
    screen(app, 60, 24);
    app.release()
}

#[test]
fn a_drag_over_wrapped_and_indented_text_copies_the_rows_shown() {
    let mut app = app_with_comment();
    // The comment breaks at the edge of the view and continues under its indent: its rows are
    // copied as they are shown, without the spaces after them or the indent drawn again.
    let (column, row) = find(&mut app, 60, 24, "The file");
    let (end, below) = find(&mut app, 60, 24, "goes.");
    let copied = drag(&mut app, (column, row), (end + 4, below));
    let wrapped = "The file is crates/wf-cli/src/dashboard/app/mouse\n.rs, where the drag goes.";
    assert_eq!(copied, Some(Effect::Copy(wrapped.to_owned())));
    // Up the text, the same; a row's indent is part of it, as shown.
    let (time, above) = find(&mut app, 60, 24, "07:00");
    let copied = drag(&mut app, (column + 10, row), (time, above));
    let indented = "07:00  @ada · commented\n         The file is";
    assert_eq!(copied, Some(Effect::Copy(indented.to_owned())));
    // Past the end of a row, the selection takes it to its end.
    let copied = drag(&mut app, (column, row), (58, row));
    let row_shown = "The file is crates/wf-cli/src/dashboard/app/mouse";
    assert_eq!(copied, Some(Effect::Copy(row_shown.to_owned())));
}

#[test]
fn the_selection_is_highlighted_and_stays_on_its_text_as_it_scrolls_until_esc() {
    let (mut app, opened) = scrolled_item(60);
    let (column, row) = find(&mut app, 60, 24, "line 5");
    let copied = drag(&mut app, (column, row), (column + 5, row + 1));
    assert_eq!(copied, Some(Effect::Copy("line 5\nline 6".to_owned())));
    let shown = Drawn::of(&mut app, 60, 24);
    assert_eq!(shown.bg_at(column, row), Some(accent_dimmed()));
    assert_eq!(shown.bg_at(column + 5, row + 1), Some(accent_dimmed()));
    // Nor the margin, nor the spaces after the text.
    assert_ne!(shown.bg_at(column - 1, row), Some(accent_dimmed()));
    assert_ne!(shown.bg_at(column + 6, row + 1), Some(accent_dimmed()));
    // Scrolled, it goes up with its text.
    press(&mut app, KeyCode::Char('j'));
    let (column, row) = find(&mut app, 60, 24, "line 5");
    let shown = Drawn::of(&mut app, 60, 24);
    assert_eq!(shown.bg_at(column, row), Some(accent_dimmed()));
    assert_ne!(shown.bg_at(column, row + 2), Some(accent_dimmed()));
    // Esc lets go of it, and only of it.
    press(&mut app, KeyCode::Esc);
    let shown = Drawn::of(&mut app, 60, 24);
    assert_ne!(shown.bg_at(column, row), Some(accent_dimmed()));
    assert_eq!(app.path(), vec![opened.detail]);
}

#[test]
fn a_click_without_a_drag_still_opens_a_link_and_lets_go_of_the_selection() {
    let mut app = app_with_links();
    let (column, row) = find(&mut app, 60, 24, "Fix error spans");
    assert!(drag(&mut app, (column, row), (column + 8, row)).is_some());
    let parse = Detail::Item(ItemId::from_bytes([1; 32]));
    let (column, row) = find(&mut app, 60, 24, "#aeaqca");
    // A drag from the link selects it rather than opening it.
    let copied = drag(&mut app, (column, row), (column + 6, row));
    assert_eq!(copied, Some(Effect::Copy("#aeaqca".to_owned())));
    assert_ne!(app.path(), vec![parse.clone()]);
    // Pressed and let go where it was pressed, it opens.
    app.press(column + 1, row);
    assert!(app.selection.is_none());
    assert_eq!(app.release(), None);
    assert_eq!(app.path(), vec![parse]);
}

#[test]
fn a_drag_over_a_transcript_leaves_out_its_bar_and_chevrons() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    app.transcribed(coder.id, &coder_transcript());
    open_through_item(&mut app, coder.id);
    let mut snapshot = snapshot();
    snapshot.in_view = Some(session_in_view(coder));
    app.refresh(snapshot);
    // From the left edge, over the cursor's bar, to past the end of a row.
    let (_, heading) = find(&mut app, 60, 24, "coder  00:00");
    let (_, said) = find(&mut app, 60, 24, "The loader now");
    let copied = drag(&mut app, (1, heading), (58, said));
    let text = "coder  00:00\n  ✓ Read  crates/wf-core/src/policy.rs             1.0s\n\n  The loader now defers parsing until the first access.";
    assert_eq!(copied, Some(Effect::Copy(text.to_owned())));
}
