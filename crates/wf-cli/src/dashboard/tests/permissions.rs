//! Dashboard tests: permissions.

use super::support::*;
use crate::dashboard::app::{App, CONFIRM_LASTS_MS, Prompt, Tab};
use crate::dashboard::snapshot::InboxEntry;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Modifier;
use wf_harness::Permission;

#[test]
fn a_tip_shows_beside_the_latest_event_or_not_at_all() {
    let mut app = app();
    let event = "07:04  #ambqga  @ada/coder/pp74s3 · submitted 3e8a1c";
    let (deny, row) = find(&mut app, ROOMY, 24, "a / d");
    app.hover(deny + 4, row);
    assert_tip(&mut app, "deny the request");
    assert_eq!(find(&mut app, ROOMY, 24, event), (1, LATEST));
    // Where the latest event leaves no room for it, the tip is left out, not cut.
    let (deny, row) = find(&mut app, 60, 24, "a / d");
    app.hover(deny + 4, row);
    let narrow = screen(&mut app, 60, 24);
    let latest = narrow.lines().nth(usize::from(LATEST)).unwrap();
    assert!(!latest.contains("deny"), "{narrow}");
    assert_eq!(find(&mut app, 60, 24, event), (1, LATEST));
}

#[test]
fn one_click_on_allow_allows_nothing_and_a_second_allows() {
    let mut app = app();
    let (allow, row) = find(&mut app, ROOMY, 24, "a / d");
    app.hover(allow, row);
    assert_tip(&mut app, "allow the request: click twice");
    assert_eq!(app.click(allow, row), None);
    assert_tip(&mut app, "allow: click again to confirm");
    assert_eq!(app.click(allow, row), permit(Permission::Allow));
}

#[test]
fn a_click_on_deny_denies_at_once() {
    let mut app = app();
    let (allow, row) = find(&mut app, ROOMY, 24, "a / d");
    app.hover(allow + 4, row);
    assert_tip(&mut app, "deny the request");
    assert_eq!(app.click(allow + 4, row), permit(Permission::Deny));
}

#[test]
fn a_first_click_on_allow_lapses_after_its_time_or_on_anything_else() {
    let mut app = app();
    let (allow, row) = find(&mut app, 60, 24, "a / d");
    // Another click in between.
    app.click(allow, row);
    let (live, counts) = find(&mut app, 60, 24, "2 live");
    app.click(live, counts);
    assert_eq!(app.click(allow, row), None);
    // A key in between.
    press(&mut app, KeyCode::Char('?'));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.click(allow, row), None);
    // Too long in between.
    let mut later = snapshot();
    later.now_ms = NOW_MS + CONFIRM_LASTS_MS;
    app.refresh(later.clone());
    assert!(!screen(&mut app, 60, 24).contains("allow: click again to confirm"));
    assert_eq!(app.click(allow, row), None);
    // Its request answered in between, by another.
    let mut answered = later;
    answered.waiting.remove(0);
    app.refresh(answered);
    assert_eq!(app.unconfirmed_allow, None);
}

#[test]
fn the_answers_under_a_session_and_in_the_footer_are_buttons_too() {
    let mut app = app();
    // In the footer of the Now tab.
    let (allow, row) = find(&mut app, 60, 24, "a allow");
    assert_eq!(app.click(allow, row), None);
    assert_eq!(app.click(allow, row), permit(Permission::Allow));
    let (deny, row) = find(&mut app, 60, 24, "d deny");
    assert_eq!(app.click(deny, row), permit(Permission::Deny));
    // Under the transcript, above the footer.
    let coder = app.snapshot.working[0].clone();
    open_through_item(&mut app, coder.id);
    let mut snapshot = snapshot();
    snapshot.in_view = Some(session_in_view(coder));
    app.refresh(snapshot);
    let (allow, row) = find(&mut app, 60, 24, "a allow");
    assert!(row < LATEST);
    assert_eq!(app.click(allow, row), None);
    assert_eq!(app.click(allow, row), permit(Permission::Allow));
    let (deny, row) = find(&mut app, 60, 24, "d deny");
    assert!(row < LATEST);
    assert_eq!(app.click(deny, row), permit(Permission::Deny));
}

#[test]
fn the_title_of_the_keys_is_not_dimmed_as_their_border() {
    let mut app = app();
    press(&mut app, KeyCode::Char('?'));
    let (title, row) = find(&mut app, 60, 18, "▐keys▌");
    for column in title..title + "▐keys▌".chars().count() as u16 {
        let style = Drawn::of(&mut app, 60, 18).style_at(column, row);
        assert!(!style.add_modifier.contains(Modifier::DIM), "{column}");
    }
    let border = Drawn::of(&mut app, 60, 18).style_at(title - 1, row);
    assert!(border.add_modifier.contains(Modifier::DIM));
}

#[test]
fn a_click_on_a_count_in_the_header_does_nothing() {
    let mut app = app();
    let before = screen(&mut app, 60, 24);
    for count in ["2 live", "1 parked", "14 open", "1 blocked"] {
        let (column, row) = find(&mut app, 60, 24, count);
        assert!(!app.hover(column, row), "{count}");
        assert_eq!(app.click(column, row), None, "{count}");
        assert_eq!(app.tab, Tab::Now, "{count}");
        assert_eq!(screen(&mut app, 60, 24), before, "{count}");
    }
}

#[test]
fn an_inactive_tab_under_the_pointer_is_drawn_stronger_than_the_others() {
    use ratatui::style::Modifier;
    let mut app = app();
    let (items, row) = find(&mut app, 60, 24, "2 Items");
    let (agents, _) = find(&mut app, 60, 24, "3 Agents");
    let (now, _) = find(&mut app, 60, 24, "1 Now");
    let modifiers =
        |app: &mut App, column| Drawn::of(app, 60, 24).style_at(column, row).add_modifier;
    let bg = |app: &mut App, column| Drawn::of(app, 60, 24).bg_at(column, row);
    assert!(modifiers(&mut app, items).contains(Modifier::DIM));
    assert!(app.hover(items, row));
    assert!(!modifiers(&mut app, items).contains(Modifier::DIM));
    assert_ne!(bg(&mut app, items), tab_active().bg);
    assert!(modifiers(&mut app, agents).contains(Modifier::DIM));
    assert_eq!(bg(&mut app, now), tab_active().bg);
    // Along the same tab nothing is drawn again; off it, it is dim again.
    assert!(!app.hover(items + 3, row));
    assert!(app.hover(items, row + 3));
    assert!(modifiers(&mut app, items).contains(Modifier::DIM));
}

#[test]
fn a_chord_that_is_not_bound_answers_nothing() {
    let chords = |key| {
        [KeyModifiers::CONTROL, KeyModifiers::ALT]
            .map(|modifiers| KeyEvent::new(KeyCode::Char(key), modifiers))
    };
    let mut app = app();
    let before = screen(&mut app, 60, 24);
    for key in ('a'..='z').filter(|key| !['c', 'o'].contains(key)) {
        for chord in chords(key) {
            assert_eq!(app.key(chord), None, "{chord:?}");
            assert_eq!(screen(&mut app, 60, 24), before, "{chord:?}");
        }
    }
    // Nor does one answer the question in the footer, or send the text typed there.
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('v'));
    for chord in chords('a').into_iter().chain(chords('r')) {
        assert_eq!(app.key(chord), None, "{chord:?}");
        assert!(matches!(app.prompt, Some(Prompt::Verdict { .. })));
    }
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Char('c'));
    type_text(&mut app, "Half a thought");
    let alt_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT);
    assert_eq!(app.key(alt_enter), None);
    // Those that edit the text still do.
    app.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    let Some(Prompt::Comment { input, .. }) = &app.prompt else {
        panic!("{:?}", app.prompt);
    };
    assert_eq!(input.value(), "Half a ");
}

/// The dashboard with the coder asking to run `command`.
fn asking_for(command: &str) -> App {
    let mut app = app();
    let mut snapshot = snapshot();
    let Some(InboxEntry::Permission { what, .. }) = snapshot.waiting.first_mut() else {
        panic!("{:?}", snapshot.waiting.first());
    };
    *what = command.to_owned();
    app.refresh(snapshot);
    app
}

#[test]
fn a_command_cut_short_on_its_row_is_read_in_full_before_it_is_allowed() {
    let mut app = asking_for(&format!(
        "Bash: echo {}\nrm -rf target \u{1b}[8m",
        "x".repeat(70)
    ));
    assert!(!screen(&mut app, 60, 24).contains("rm -rf"));
    assert_eq!(press(&mut app, KeyCode::Char('a')), None);
    show_requests_item(&mut app, "the item".to_owned());
    let shown = screen(&mut app, 60, 24);
    // What would not show is written out.
    assert!(shown.contains("rm -rf target \\u{1b}[8m"), "{shown}");
    assert!(shown.contains("the item"), "{shown}");
    assert!(shown.contains("a allow"), "{shown}");
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
}

#[test]
fn a_request_longer_than_the_screen_is_allowed_once_its_end_was_scrolled_to() {
    let command: String = (1..=30).map(|line| format!("step {line}\n")).collect();
    let mut app = asking_for(&command);
    press(&mut app, KeyCode::Char('a'));
    show_requests_item(&mut app, "the item\n".repeat(60));
    assert!(!screen(&mut app, 60, 24).contains("step 30"));
    assert_eq!(press(&mut app, KeyCode::Char('a')), None);
    let shown = screen(&mut app, 60, 24);
    assert!(shown.contains("read the request to its end"), "{shown}");
    press(&mut app, KeyCode::PageDown);
    assert!(screen(&mut app, 60, 24).contains("step 30"));
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
    // Past it, `a` goes back to it rather than allow what is no longer on screen.
    press(&mut app, KeyCode::Char('G'));
    assert!(!screen(&mut app, 60, 24).contains("step"));
    assert_eq!(press(&mut app, KeyCode::Char('a')), None);
    assert!(screen(&mut app, 60, 24).contains("step 1"));
}

#[test]
fn beside_the_list_a_request_is_read_and_allowed_without_opening_it() {
    let mut app = app();
    app.resize(130, 24);
    screen(&mut app, 130, 24);
    show_requests_item(&mut app, "the item".to_owned());
    screen(&mut app, 130, 24);
    assert!(app.list_has_keys());
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
}

#[test]
fn a_session_shows_its_request_over_several_rows() {
    let mut app = asking_for(&format!("Bash: echo {} && rm -rf target", "x".repeat(60)));
    let coder = app.snapshot.working[0].clone();
    open_through_item(&mut app, coder.id);
    let mut snapshot = app.snapshot.clone();
    snapshot.in_view = Some(session_in_view(coder));
    app.refresh(snapshot);
    let shown = screen(&mut app, 60, 24);
    assert!(shown.contains("rm -rf target"), "{shown}");
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
}
