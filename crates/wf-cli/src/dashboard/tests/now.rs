//! Dashboard tests: now.

use super::support::*;
use crate::dashboard::app::{App, Effect, LogEntry, NowRow, Prompt, STATUS_LASTS_MS, Scroll, Tab};
use crate::dashboard::snapshot::{
    Detail, InView, InboxEntry, MentionEntry, RowItem, Snapshot, Sources, Wanted,
};
use crate::render;
use crate::view::{Flag, HoldScopeView, HoldView, TaskRefView};
use jiff::tz::TimeZone;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use wf_core::id::{CommentId, HashId, SessionId, TaskId};
use wf_core::inbox::{InboxKind, Unread};
use wf_harness::Permission;

#[test]
fn the_now_tab_shows_what_waits_what_works_and_what_is_flagged() {
    let mut app = app();
    let coder = app.snapshot.working[0].id;
    app.transcribed(coder, &coder_transcript());
    insta::assert_snapshot!(screen(&mut app, 60, 22));
}

/// A v2 session whose turn is over while its agent works on in the background says what runs
/// there on its line, and nothing once it is done.
#[test]
fn a_session_line_says_what_runs_in_the_background_after_the_turn() {
    let mut app = app();
    let coder = app.snapshot.working[0].id;
    let idle = |seconds, background: serde_json::Value| {
        update(
            seconds,
            serde_json::json!({"sessionUpdate": "state_update", "state": "idle", "background": background}),
        )
    };
    let mut entries = vec![entry(
        0,
        wf_harness::Direction::ToAgent,
        serde_json::json!({"id": 1, "method": "session/prompt", "params": {"prompt": [{"type": "text", "text": "Test it."}]}}),
    )];
    for (terminal, command) in [("t1", "cargo test"), ("t2", "cargo clippy")] {
        entries.push(update(
            1,
            serde_json::json!({"sessionUpdate": "terminal_update", "terminalId": terminal, "command": command}),
        ));
    }
    entries.push(idle(
        2,
        serde_json::json!([
            {"type": "terminal", "terminalId": "t1"},
            {"type": "terminal", "terminalId": "t2"},
        ]),
    ));
    app.transcribed(coder, &entries);
    let shown = screen(&mut app, 60, 22);
    assert!(
        shown.contains("⠋ 2 in the background: cargo test, cargo clippy"),
        "{shown}"
    );
    app.transcribed(coder, &[idle(3, serde_json::json!([]))]);
    let shown = screen(&mut app, 60, 22);
    assert!(!shown.contains("in the background"), "{shown}");
}

/// [`snapshot`] with two mentions on `#spans`, the newer second, and one on `#parse`.
fn with_mentions() -> Snapshot {
    let mention = |item_seed: u8, title: &str, comment: u8, text: &str| MentionEntry {
        item: RowItem::Task(item(item_seed, title)),
        comment: CommentId::from_bytes([comment; 32]),
        by: "coder".to_owned(),
        text: text.to_owned(),
    };
    Snapshot {
        mentions: vec![
            mention(
                2,
                "Fix error spans",
                31,
                "@ada the spans moved to Location\nsee below",
            ),
            mention(2, "Fix error spans", 32, "@ada and the tests with them"),
            mention(
                1,
                "Parse config lazily",
                33,
                "@ada FYI the loader is lazy now",
            ),
        ],
        ..snapshot()
    }
}

#[test]
fn mentions_have_their_own_section_below_what_waits_on_the_principal() {
    let mut app = App::new(with_mentions(), TimeZone::UTC);
    for _ in 0..3 {
        press(&mut app, KeyCode::Char('j'));
    }
    assert_eq!(
        app.now.selection.get(),
        Some(&NowRow::Mention(CommentId::from_bytes([31; 32]))),
        "the mentions come after what waits"
    );
    insta::assert_snapshot!(screen(&mut app, 60, 26));
}

#[test]
fn m_marks_the_mentions_on_the_selected_mentions_item_read_up_to_the_newest_listed() {
    let mut app = App::new(with_mentions(), TimeZone::UTC);
    app.resize(60, 26);
    let spans = item(2, "Fix error spans").id;
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        None,
        "a permission request is selected, not a mention"
    );
    for _ in 0..3 {
        press(&mut app, KeyCode::Char('j'));
    }
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        Some(Effect::MarkRead {
            item: spans.into(),
            unread: Unread::Mentions {
                up_to: CommentId::from_bytes([32; 32])
            },
        })
    );
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        Some(Effect::MarkRead {
            item: item(1, "Parse config lazily").id.into(),
            unread: Unread::Mentions {
                up_to: CommentId::from_bytes([33; 32])
            },
        })
    );

    // Opening a mention opens its item, and reads nothing: the key acts on the list only.
    press(&mut app, KeyCode::Char('k'));
    assert_eq!(press(&mut app, KeyCode::Enter), None);
    assert_eq!(app.wanted().detail, Some(Detail::Task(spans)));
    assert_eq!(press(&mut app, KeyCode::Char('M')), None);
}

#[test]
fn m_marks_the_selected_draft_read_with_the_mentions_on_it() {
    let draft = |drafted: TaskRefView| InboxEntry::Draft {
        item: RowItem::Task(drafted),
        what: "drafted by @coder".to_owned(),
    };
    let (bare, mentioned) = (item(4, "Held draft"), item(2, "Fix error spans"));
    let mut snapshot = with_mentions();
    snapshot.waiting = vec![
        InboxEntry::Notice {
            item: item(5, "Stuck"),
            kind: InboxKind::Recovery,
            what: "a session did not finish".to_owned(),
        },
        draft(bare.clone()),
        draft(mentioned.clone()),
    ];
    let mut app = App::new(snapshot, TimeZone::UTC);
    app.resize(60, 26);
    let offers_it = |app: &mut App| screen(app, 60, 26).contains("mark read");
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        None,
        "sessions that did not finish cannot be marked read"
    );
    assert!(!offers_it(&mut app));

    press(&mut app, KeyCode::Char('j'));
    assert!(offers_it(&mut app));
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        Some(Effect::MarkRead {
            item: bare.id.into(),
            unread: Unread::Draft,
        })
    );

    let both = Some(Effect::MarkRead {
        item: mentioned.id.into(),
        unread: Unread::DraftAndMentions {
            up_to: CommentId::from_bytes([32; 32]),
        },
    });
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(press(&mut app, KeyCode::Char('M')), both);
    press(&mut app, KeyCode::Char('j'));
    assert!(matches!(app.now.selection.get(), Some(NowRow::Mention(_))));
    assert_eq!(
        press(&mut app, KeyCode::Char('M')),
        both,
        "the same from a mention on the draft"
    );
}

#[test]
fn a_flag_about_an_item_opens_the_item() {
    let mut app = app();
    press(&mut app, KeyCode::Char('G'));
    assert!(matches!(app.now.selection.get(), Some(NowRow::Flag(_))));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Task(item(4, "Watch").id)));
}

#[test]
fn a_flag_about_no_item_opens_in_full_with_its_command_on_its_own_line() {
    let flag = Flag::UnreadablePolicy {
        error: "unknown field `review_levels` in the policy of 2026-10-14, expected one of `tasks`, `merge`, `recovery`".to_owned(),
    };
    let mut flagged = snapshot();
    flagged.flagged = vec![flag.clone()];
    let mut app = App::new(flagged.clone(), TimeZone::UTC);
    app.resize(44, 24);
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Flag(flag.clone())));
    flagged.in_view = Some(InView::Flag {
        text: render::flag_detail_for(&flag, Some(42)).into(),
        flag,
    });
    app.refresh(flagged);
    insta::assert_snapshot!(screen(&mut app, 44, 24));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.wanted().detail, None);
}

#[test]
fn keys_switch_tabs_and_quit() {
    let mut app = app();
    assert_eq!(press(&mut app, KeyCode::Char('3')), None);
    assert_eq!(app.tab, Tab::Agents);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.tab, Tab::Log);
    press(&mut app, KeyCode::Tab);
    assert_eq!(app.tab, Tab::Now);
    press(&mut app, KeyCode::BackTab);
    assert_eq!(app.tab, Tab::Log);
    assert_eq!(press(&mut app, KeyCode::Char('q')), Some(Effect::Quit));
}

#[test]
fn the_selection_stays_on_its_row_when_rows_come_and_go() {
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    let review = app.now.selection.get().cloned();
    assert!(matches!(review, Some(NowRow::Waiting(_))));
    let mut answered = snapshot();
    answered.waiting.remove(0);
    app.refresh(answered);
    assert_eq!(app.now.selection.get().cloned(), review);
    let mut reviewed = snapshot();
    reviewed.waiting.clear();
    app.refresh(reviewed);
    // The row is gone: the selection stays where it was.
    assert_eq!(
        app.now.selection.get(),
        Some(&NowRow::Session(SessionId::from_bytes([12; 32])))
    );
}

#[test]
fn a_session_opens_on_its_transcript_and_esc_goes_back() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    app.transcribed(coder.id, &coder_transcript());
    // The permission request of the coder is selected first; it opens the coder's item, and
    // the item its session.
    open_through_item(&mut app, coder.id);
    assert_eq!(app.wanted().detail, Some(Detail::Session(coder.id)));
    let mut snapshot = snapshot();
    let parse = coder.task;
    snapshot.in_view = Some(session_in_view(coder));
    app.refresh(snapshot);
    insta::assert_snapshot!(screen(&mut app, 60, 16));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.wanted().detail, Some(Detail::Task(parse)));
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.wanted().detail, None);
}

#[test]
fn a_wide_window_shows_the_selection_beside_the_list() {
    let mut app = app();
    app.resize(130, 24);
    let blocked = SessionId::from_bytes([12; 32]);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    let mut snapshot = snapshot();
    let spans = snapshot.working[1].task;
    assert_eq!(app.wanted().detail, Some(Detail::Task(spans)));
    snapshot.in_view = Some(task_in_view(
        spans,
        "Fix error spans\n".to_owned(),
        Some(blocked),
    ));
    app.refresh(snapshot);
    insta::assert_snapshot!(screen(&mut app, 130, 14));
}

#[test]
fn h_and_l_fold_the_list_or_the_detail_to_a_strip() {
    use ratatui::crossterm::event::KeyModifiers;
    let mut app = app();
    app.resize(130, 24);
    for _ in 0..4 {
        press(&mut app, KeyCode::Char('j'));
    }
    let mut snapshot = snapshot();
    let blocked = &snapshot.working[1];
    snapshot.in_view = Some(task_in_view(
        blocked.task,
        "Fix error spans\n".to_owned(),
        Some(blocked.id),
    ));
    app.refresh(snapshot);
    // The list takes the window; the detail is a strip at the right.
    press(&mut app, KeyCode::Char('H'));
    assert!(app.list_has_keys());
    assert_eq!(app.wanted().detail, None);
    insta::assert_snapshot!("list_only", screen(&mut app, 130, 14));
    // H again goes no further; L brings both back, the list keeping the keys.
    press(&mut app, KeyCode::Char('H'));
    insta::assert_snapshot!("list_only", screen(&mut app, 130, 14));
    press(&mut app, KeyCode::Char('L'));
    assert!(app.list_has_keys());
    insta::assert_snapshot!(
        "a_wide_window_shows_the_selection_beside_the_list",
        screen(&mut app, 130, 14)
    );
    // Shift → gives the detail the window, with the list a strip at the left.
    app.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT));
    assert!(!app.list_has_keys());
    insta::assert_snapshot!("detail_only", screen(&mut app, 130, 14));
    // Esc goes back to the list in the whole window, as in a narrow one.
    press(&mut app, KeyCode::Esc);
    assert!(app.list_has_keys());
    insta::assert_snapshot!("list_only", screen(&mut app, 130, 14));
    // Enter opens the detail in the whole window again; shift ← brings both back.
    press(&mut app, KeyCode::Enter);
    app.key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
    assert!(!app.list_has_keys());
    insta::assert_snapshot!("both_with_the_detail_keys", screen(&mut app, 130, 14));
}

#[test]
fn a_click_on_the_strip_brings_both_panes_back() {
    let mut app = app();
    app.resize(130, 24);
    press(&mut app, KeyCode::Char('L'));
    screen(&mut app, 130, 14);
    // The list and the detail side by side have a rule between them.
    let side_by_side = |app: &mut App| screen(app, 130, 14).contains('│');
    // The list folded away to the left: a click in the detail does nothing to the panes.
    app.click(60, 8);
    assert!(!side_by_side(&mut app));
    app.click(0, 8);
    assert!(side_by_side(&mut app));
    assert!(!app.list_has_keys());
    // Neither H nor L does anything on the Log tab, or in a narrow window.
    press(&mut app, KeyCode::Char('4'));
    press(&mut app, KeyCode::Char('H'));
    press(&mut app, KeyCode::Char('1'));
    assert!(side_by_side(&mut app));
    app.resize(60, 24);
    press(&mut app, KeyCode::Char('H'));
    app.resize(130, 24);
    assert!(side_by_side(&mut app));
}

#[test]
fn an_item_detail_shows_the_item_as_wf_item_show_prints_it() {
    let mut app = app();
    let spans = TaskId::from_bytes([2; 32]);
    app.open_task(spans);
    let mut snapshot = snapshot();
    snapshot.in_view = Some(task_in_view(
        spans,
        "◐ #cicicicicici (active) Fix error spans\n\nThe span is lost.\n".to_owned(),
        Some(SessionId::from_bytes([12; 32])),
    ));
    app.refresh(snapshot);
    insta::assert_snapshot!(screen(&mut app, 60, 10));
}

#[test]
fn enter_on_what_waits_opens_the_item_with_its_notice_in_view() {
    let held = item(4, "Held draft");
    let what = "drafted by @ada: release it with `wf task open 4`, edit it, or cancel it with `wf task cancel 4`";
    let mut snapshot = snapshot();
    snapshot.waiting = vec![InboxEntry::Draft {
        item: RowItem::Task(held.clone()),
        what: what.to_owned(),
    }];
    let mut app = App::new(snapshot.clone(), TimeZone::UTC);
    app.resize(60, 24);
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.wanted().detail, Some(Detail::Task(held.id)));
    assert_eq!(
        app.on_screen().map(|opened| opened.scroll),
        Some(Scroll::At(0))
    );
    // As `wf task show` renders it, with a long body under the notice.
    let bar = "\x1b[33m┃\x1b[0m";
    let mut text =
        format!("◎ #aqcaqcaqcaqc (draft) Held draft\n\n  {bar} \x1b[1;33mdraft\x1b[0m\n");
    for line in textwrap::wrap(what, 50) {
        text.push_str(&format!("  {bar} {line}\n"));
    }
    text.push_str(&format!("  {bar} Nobody has answered it for a day.\n\n"));
    for line in 1..=30 {
        text.push_str(&format!("  body line {line}\n"));
    }
    snapshot.in_view = Some(task_in_view(held.id, text, None));
    app.refresh(snapshot);
    let shown = screen(&mut app, 60, 16);
    assert!(shown.contains("┃ draft"), "{shown}");
    assert!(shown.contains("┃ edit it, or cancel it with"), "{shown}");
    assert!(shown.contains("answered it for a day."), "{shown}");
}

#[test]
fn scrolling_stops_at_the_end_of_a_detail() {
    let mut app = app();
    let spans = TaskId::from_bytes([2; 32]);
    app.open_task(spans);
    let mut snapshot = snapshot();
    let text: String = (1..=12).map(|line| format!("line {line}\n")).collect();
    snapshot.in_view = Some(task_in_view(spans, text, None));
    app.refresh(snapshot);
    // Drawn after each key, as the dashboard is.
    for _ in 0..20 {
        press(&mut app, KeyCode::Char('j'));
        screen(&mut app, 60, 10);
    }
    let at_end = screen(&mut app, 60, 10);
    assert!(at_end.contains("line 12"));
    press(&mut app, KeyCode::Char('k'));
    assert_ne!(screen(&mut app, 60, 10), at_end);
    press(&mut app, KeyCode::PageDown);
    assert_eq!(screen(&mut app, 60, 10), at_end);
    // Above the top of the log, which starts at its end.
    press(&mut app, KeyCode::Char('4'));
    let at_end = screen(&mut app, 60, 8);
    for _ in 0..10 {
        press(&mut app, KeyCode::Char('k'));
        screen(&mut app, 60, 8);
    }
    let at_top = screen(&mut app, 60, 8);
    assert_ne!(at_top, at_end);
    press(&mut app, KeyCode::PageUp);
    assert_eq!(screen(&mut app, 60, 8), at_top);
    press(&mut app, KeyCode::Char('j'));
    assert_ne!(screen(&mut app, 60, 8), at_top);
    // At its end, the log follows what is added.
    press(&mut app, KeyCode::PageDown);
    screen(&mut app, 60, 8);
    app.logged([log_entry("07:09  #ambqga  @ada · resolved b72c\n")]);
    assert!(screen(&mut app, 60, 8).contains("b72c"));
}

#[test]
fn scrolled_up_text_holds_still_and_follows_again_at_its_end() {
    let mut app = app();
    press(&mut app, KeyCode::Char('4'));
    let lines = |from: usize, to: usize| -> Vec<LogEntry> {
        (from..=to)
            .map(|line| log_entry(format!("07:{line:02}  @ada · line {line}\n")))
            .collect()
    };
    app.logged(lines(10, 30));
    screen(&mut app, 60, 10);
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('k'));
    // The body, without the latest event under it, nor the position at its right end, which
    // moves up as the text grows.
    let body = |app: &mut App| -> Vec<String> {
        screen(app, 60, 10)
            .lines()
            .skip(3)
            .take(4)
            .map(|line| line.chars().take(50).collect())
            .collect()
    };
    let scrolled = body(&mut app);
    // What is added below does not move what is being read.
    app.logged(lines(31, 35));
    assert_eq!(body(&mut app), scrolled);
    // Back at the end, the log follows again.
    for _ in 0..10 {
        press(&mut app, KeyCode::Char('j'));
        screen(&mut app, 60, 10);
    }
    app.logged(lines(36, 36));
    assert!(screen(&mut app, 60, 10).contains("line 36"));
}

#[test]
fn the_log_tab_follows_the_stream_and_filters_it() {
    let mut app = app();
    press(&mut app, KeyCode::Char('4'));
    insta::assert_snapshot!("log", screen(&mut app, 60, 9));
    press(&mut app, KeyCode::Char('/'));
    for character in "ambq".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    // The filter applies while it is typed, and `q` is text, not quitting.
    assert_eq!(press(&mut app, KeyCode::Char('q')), None);
    press(&mut app, KeyCode::Backspace);
    insta::assert_snapshot!("log_filtered", screen(&mut app, 60, 9));
    press(&mut app, KeyCode::Enter);
    assert_eq!(app.log_entries().count(), 1);
    // The filter stays in the footer, with how many lines pass it.
    let shown = screen(&mut app, 60, 9);
    let footer = shown.lines().last().unwrap();
    assert!(footer.starts_with("\"▐/▌ ambq  1 of 2 · "), "{footer}");
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.log_entries().count(), 2);
    let shown = screen(&mut app, 60, 9);
    assert!(!shown.lines().last().unwrap().contains("▐/▌"), "{shown}");
}

#[test]
fn the_log_tab_stays_the_same_however_often_it_is_drawn() {
    let mut app = app();
    press(&mut app, KeyCode::Char('4'));
    let drawn_once = screen(&mut app, 60, 12);
    for _ in 0..20 {
        assert_eq!(screen(&mut app, 60, 12), drawn_once);
    }
    // What comes in later follows the last event without a gap.
    app.logged([log_entry("07:05  @ada · the next\n")]);
    let shown = screen(&mut app, 60, 12);
    let rows: Vec<&str> = shown.lines().collect();
    let last = rows
        .iter()
        .position(|row| row.contains("in_review"))
        .unwrap();
    assert!(rows[last + 1].contains("07:05"), "{shown}");
}

#[test]
fn a_filter_no_event_matches_says_so_until_one_does() {
    let mut app = app();
    press(&mut app, KeyCode::Char('4'));
    press(&mut app, KeyCode::Char('/'));
    for character in "zebra".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    for _ in 0..3 {
        let shown = screen(&mut app, 60, 12);
        assert!(shown.contains("no events match the filter"), "{shown}");
    }
    app.logged([log_entry("07:05  @ada · a zebra\n")]);
    let shown = screen(&mut app, 60, 12);
    assert!(shown.contains("a zebra"), "{shown}");
    assert!(!shown.contains("no events match"), "{shown}");
}

#[test]
fn the_log_tab_scrolls_to_the_first_event_and_dates_each_day() {
    let mut app = app();
    press(&mut app, KeyCode::Char('4'));
    let next_day = jiff::civil::date(2026, 10, 10);
    app.logged(
        (1..=3000).map(|event| LogEntry::new(next_day, format!("08:00  @ada · event {event}\n"))),
    );
    assert!(screen(&mut app, 60, 12).contains("event 3000"));
    press(&mut app, KeyCode::Char('g'));
    insta::assert_snapshot!("log_from_the_start", screen(&mut app, 60, 12));
    // What comes in later on a day already headed gets no second date.
    app.logged([LogEntry::new(
        next_day,
        "08:01  @ada · the last\n".to_owned(),
    )]);
    press(&mut app, KeyCode::Char('G'));
    let at_end = screen(&mut app, 60, 12);
    assert!(at_end.contains("the last"), "{at_end}");
    assert!(!at_end.contains("2026-10-10"), "{at_end}");
    // A filter leaves out the days none of whose events pass.
    press(&mut app, KeyCode::Char('/'));
    for character in "event 2999".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    let filtered = screen(&mut app, 60, 12);
    assert!(filtered.contains("── 2026-10-10 ──"), "{filtered}");
    assert!(!filtered.contains("2026-10-09"), "{filtered}");
}

#[test]
fn a_permission_request_is_answered_where_it_is_listed() {
    let mut app = app();
    let coder = SessionId::from_bytes([11; 32]);
    assert_eq!(
        read_then_press(&mut app, KeyCode::Char('a')),
        permit(Permission::Allow)
    );
    press(&mut app, KeyCode::Esc);
    assert_eq!(
        press(&mut app, KeyCode::Char('d')),
        permit(Permission::Deny)
    );
    // On the coder's working session as well.
    press(&mut app, KeyCode::Char('G'));
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('k'));
    press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.now.selection.get(), Some(&NowRow::Session(coder)));
    assert_eq!(
        read_then_press(&mut app, KeyCode::Char('d')),
        permit(Permission::Deny)
    );
    press(&mut app, KeyCode::Esc);
    // The row opens the item, but `x` still stops its session.
    press(&mut app, KeyCode::Char('x'));
    assert!(matches!(app.prompt, Some(Prompt::Stop { session, .. }) if session == coder));
    press(&mut app, KeyCode::Esc);
    // Nothing else waits on the parked coder.
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(press(&mut app, KeyCode::Char('a')), None);
}

#[test]
fn right_on_a_session_opens_its_item_then_its_transcript_and_esc_goes_back_to_the_item() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    let (item, session) = (HashId::short(&coder.task), HashId::short(&coder.id));
    app.transcribed(coder.id, &coder_transcript());
    let mut with_item = snapshot();
    with_item.in_view = Some(task_in_view(
        coder.task,
        "Parse the config lazily.\n".to_owned(),
        Some(coder.id),
    ));
    let mut with_session = snapshot();
    with_session.in_view = Some(session_in_view(coder.clone()));
    for _ in 0..3 {
        press(&mut app, KeyCode::Char('j'));
    }
    assert_eq!(app.now.selection.get(), Some(&NowRow::Session(coder.id)));
    press(&mut app, KeyCode::Right);
    app.refresh(with_item.clone());
    let shown = screen(&mut app, 60, 16);
    assert!(shown.contains(&format!("Now ›▐#{item}▌")), "{shown}");
    assert!(shown.contains("Parse the config lazily."), "{shown}");
    press(&mut app, KeyCode::Right);
    app.refresh(with_session);
    let shown = screen(&mut app, 60, 16);
    assert!(
        shown.contains(&format!("Now › #{item} ›▐◆ coder/{session} · 12m▌")),
        "{shown}"
    );
    assert!(shown.contains("The loader now defers parsing"), "{shown}");
    press(&mut app, KeyCode::Esc);
    app.refresh(with_item);
    let shown = screen(&mut app, 60, 16);
    assert!(shown.contains(&format!("Now ›▐#{item}▌")), "{shown}");
}

#[test]
fn the_item_in_the_breadcrumb_of_a_session_opened_on_now_goes_back_to_it() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    open_through_item(&mut app, coder.id);
    let mut with_session = snapshot();
    with_session.in_view = Some(session_in_view(coder.clone()));
    app.refresh(with_session);
    let (column, row) = find(
        &mut app,
        60,
        16,
        &format!("#{} ›", HashId::short(&coder.task)),
    );
    app.click(column, row);
    assert_eq!(app.wanted().detail, Some(Detail::Task(coder.task)));
}

#[test]
fn a_session_with_a_request_shows_it_under_its_transcript() {
    let mut app = app();
    let coder = app.snapshot.working[0].clone();
    app.transcribed(coder.id, &coder_transcript());
    open_through_item(&mut app, coder.id);
    let mut snapshot = snapshot();
    snapshot.in_view = Some(session_in_view(coder));
    app.refresh(snapshot);
    insta::assert_snapshot!(screen(&mut app, 60, 12));
}

#[test]
fn a_blocker_is_answered_in_the_footer() {
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(press(&mut app, KeyCode::Char('r')), None);
    for character in "Keep it on ParseError".chars() {
        // Letters that are keys elsewhere are text here.
        assert_eq!(press(&mut app, KeyCode::Char(character)), None);
    }
    insta::assert_snapshot!(screen(&mut app, 60, 8));
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Resolve {
            item: TaskId::from_bytes([2; 32]),
            blocker: CommentId::from_bytes([21; 32]),
            text: "Keep it on ParseError".to_owned(),
        })
    );
    assert!(app.prompt.is_none());
    // An empty answer resolves nothing.
    press(&mut app, KeyCode::Char('r'));
    assert_eq!(press(&mut app, KeyCode::Enter), None);
}

#[test]
fn pasted_text_goes_into_the_prompt_with_line_breaks_as_spaces() {
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('r'));
    assert!(app.paste("a\nx\r\ny"));
    // Nothing of it ran as keys: the prompt is open and nothing was answered.
    assert!(app.prompt.is_some());
    assert_eq!(
        press(&mut app, KeyCode::Enter),
        Some(Effect::Resolve {
            item: TaskId::from_bytes([2; 32]),
            blocker: CommentId::from_bytes([21; 32]),
            text: "a x y".to_owned(),
        })
    );
}

#[test]
fn pasted_text_without_a_prompt_is_ignored() {
    let mut app = app();
    assert!(!app.paste("a\nx\ny\n"));
    assert!(app.prompt.is_none());
}

#[test]
fn a_prompt_scrolls_by_cell_width_and_keeps_the_cursor_in_place() {
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('r'));
    app.paste("日本語日本語日本語日本語日本語日本語日本語日本語日本語日本語end");
    let screen = screen(&mut app, 40, 8);
    let footer = screen
        .lines()
        .rev()
        .find(|line| line.contains("end"))
        .unwrap();
    // The end shows whole, and its start is cut at a character, not in the middle of one.
    // (The test backend prints a blank after each wide character.)
    let shown: String = footer.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(shown.contains("日本語日本語日本語end"), "{footer}");
}

#[test]
fn ctrl_g_carries_what_is_typed_into_the_editor() {
    use ratatui::crossterm::event::KeyModifiers;
    let ctrl_g = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('r'));
    for character in "Keep it".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    // A plain g is text.
    assert_eq!(press(&mut app, KeyCode::Char('g')), None);
    assert_eq!(
        app.key(ctrl_g),
        Some(Effect::ResolveInEditor {
            item: TaskId::from_bytes([2; 32]),
            blocker: CommentId::from_bytes([21; 32]),
            text: "Keep itg".to_owned(),
        })
    );
    assert!(app.prompt.is_none());
    assert_eq!(
        press(&mut app, KeyCode::Char('R')),
        Some(Effect::ResolveInEditor {
            item: TaskId::from_bytes([2; 32]),
            blocker: CommentId::from_bytes([21; 32]),
            text: String::new(),
        }),
        "R starts from nothing"
    );
    press(&mut app, KeyCode::Char('c'));
    for character in "Longer than a line".chars() {
        press(&mut app, KeyCode::Char(character));
    }
    insta::assert_snapshot!(screen(&mut app, 80, 8));
    assert_eq!(
        app.key(ctrl_g),
        Some(Effect::CommentInEditor {
            item: TaskId::from_bytes([2; 32]).into(),
            text: "Longer than a line".to_owned(),
        })
    );
    assert!(app.prompt.is_none());
}

#[test]
fn a_review_asks_for_the_verdict_and_offers_the_diff_first() {
    let mut app = app();
    let archive = TaskId::from_bytes([3; 32]);
    press(&mut app, KeyCode::Char('j'));
    press(&mut app, KeyCode::Char('j'));
    assert_eq!(press(&mut app, KeyCode::Char('v')), None);
    insta::assert_snapshot!(screen(&mut app, 60, 8));
    assert_eq!(press(&mut app, KeyCode::Char('D')), None);
    assert!(app.prompt.is_none(), "the diff takes the keys");
    assert_eq!(app.wanted().detail, Some(Detail::Diff(archive)));
    // The verdict is asked for again from the diff, where `v` selects lines.
    press(&mut app, KeyCode::Char('R'));
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        Some(Effect::Approve {
            item: archive,
            reviewed: None,
            comments: Vec::new()
        })
    );
    press(&mut app, KeyCode::Char('R'));
    assert_eq!(
        press(&mut app, KeyCode::Char('r')),
        Some(Effect::RequestChanges {
            item: archive,
            reviewed: None,
            comments: Vec::new()
        })
    );
}

#[test]
fn what_an_action_did_shows_until_the_next_key() {
    let mut app = app();
    app.did("allowed: rm -rf target".to_owned(), NOW_MS);
    assert!(screen(&mut app, 60, 8).contains("✓ allowed: rm -rf target"));
    app.refresh(snapshot());
    assert!(
        screen(&mut app, 60, 8).contains("✓ allowed"),
        "a refresh keeps it"
    );
    press(&mut app, KeyCode::Char('j'));
    assert!(!screen(&mut app, 60, 8).contains("✓ allowed"));
}

#[test]
fn an_error_says_what_to_do_on_lines_of_its_own() {
    let mut app = app();
    let error = crate::report::advised(
        "the daemon does not run",
        wf_core::remedy::Remedy::run("start it", "wf daemon start"),
    );
    app.refresh_failed(&error);
    let shown = screen(&mut app, 60, 24);
    let lines: Vec<&str> = shown
        .lines()
        .map(|line| line.trim_matches('"').trim_end())
        .collect();
    let first = lines
        .iter()
        .position(|line| *line == " error: the daemon does not run")
        .unwrap_or_else(|| panic!("{shown}"));
    assert_eq!(lines[first + 1], "   start it:  wf daemon start", "{shown}");
}

#[test]
fn an_action_error_goes_away_after_its_time() {
    let mut app = app();
    app.action_failed(&anyhow::anyhow!("the daemon refused"), NOW_MS);
    let later = |ms| Snapshot {
        now_ms: NOW_MS + ms,
        ..snapshot()
    };
    app.refresh(later(STATUS_LASTS_MS - 1));
    assert!(screen(&mut app, 60, 8).contains("error: the daemon refused"));
    app.refresh(later(STATUS_LASTS_MS));
    assert!(!screen(&mut app, 60, 8).contains("error"));

    app.did("allowed: rm -rf target".to_owned(), NOW_MS);
    app.refresh(later(STATUS_LASTS_MS));
    assert!(!screen(&mut app, 60, 8).contains("✓ allowed"));
}

#[test]
fn the_bar_of_a_selected_row_of_two_lines_looks_the_same_on_both() {
    let mut app = app();
    press(&mut app, KeyCode::Char('j'));
    let drawn = Drawn::of(&mut app, 60, 22);
    let (_, first) = drawn.find("⧗ #aibaea blocker");
    let lines = drawn.lines();
    let shown: String = (first..first + 2)
        .map(|y| {
            let line = &lines[usize::from(y)];
            let (bar, text) = (drawn.style_at(0, y), drawn.style_at(3, y));
            format!("{line:?}\n  bar:  {bar:?}\n  text: {text:?}\n")
        })
        .collect();
    assert_eq!(drawn.style_at(0, first), drawn.style_at(0, first + 1));
    insta::assert_snapshot!(shown);
}

#[test]
fn the_now_tab_lists_the_other_devices_with_when_each_was_seen_and_which_are_gone() {
    use crate::view::{DevicePresence, DeviceStatus, RemovalView};

    let seen = |minutes: u64| Some(crate::view::timestamp_ms(NOW_MS - minutes * 60_000));
    let mut snapshot = snapshot();
    snapshot.devices = vec![
        DeviceStatus {
            name: "vm".to_owned(),
            presence: DevicePresence::There { last_seen: seen(1) },
        },
        DeviceStatus {
            name: "server".to_owned(),
            presence: DevicePresence::Gone {
                last_seen: seen(120),
            },
        },
        DeviceStatus {
            name: "pi".to_owned(),
            presence: DevicePresence::Gone { last_seen: None },
        },
        DeviceStatus {
            name: "lost".to_owned(),
            presence: DevicePresence::Removed {
                removal: RemovalView {
                    removed_by: "@ada".to_owned(),
                    void_events: 1,
                },
                at: crate::view::timestamp_ms(NOW_MS),
            },
        },
    ];
    let mut app = App::new(snapshot, TimeZone::UTC);
    app.resize(60, 30);
    let screen = screen(&mut app, 60, 30);
    insta::assert_snapshot!(screen);
    let (column, row) = find(&mut app, 60, 30, "gone · seen 2h00m ago");
    // In the color of what needs attention.
    let (flag_column, flag_row) = find(&mut app, 60, 30, "! #aqcaib");
    let drawn = Drawn::of(&mut app, 60, 30);
    assert_eq!(
        drawn.style_at(column, row).fg,
        drawn.style_at(flag_column, flag_row).fg
    );
}

#[test]
fn the_now_tab_lists_the_members_with_their_roles_once_there_are_several() {
    use wf_core::testing::{Fixture, member_removal, owner_added};

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let (founders, member) = (fixture.devices[0].key(), fixture.member.key());
    let body = owner_added(&state, founders, &fixture.founder, 2_000, member);
    fixture.apply(&mut state, 0, 2_000, body);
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
        own: founders,
        merges: &[],
        machine_faults: &Default::default(),
        now_ms: 3_000,
        detail_width: 60,
    };
    let taken = Snapshot::take(&sources, &[], &[], None, Vec::new(), Wanted::default());
    let mut app = App::new(taken, TimeZone::UTC);
    app.resize(60, 20);
    insta::assert_snapshot!(screen(&mut app, 60, 20));

    let workforce = fixture.workforce();
    let removed = member_removal(&fixture.founder, workforce, founders, member);
    let mut state = state.clone();
    fixture.apply(&mut state, 0, 2_500, removed);
    let graph = state.dependency_graph();
    let sources = Sources {
        state: &state,
        graph: &graph,
        ..sources
    };
    let taken = Snapshot::take(&sources, &[], &[], None, Vec::new(), Wanted::default());
    let mut app = App::new(taken, TimeZone::UTC);
    app.resize(60, 20);
    find(&mut app, 60, 20, "@grace  removed by @ada 0.5s ago");
}

#[test]
fn a_machine_fault_cut_short_in_its_row_is_in_full_in_the_detail_pane() {
    let mut snapshot = snapshot();
    snapshot.now_ms = 10 * 3_600_000;
    snapshot.waiting = vec![InboxEntry::MachineFault {
        title: "claude-code hit its usage limit".to_owned(),
        notice: wf_daemon::FaultNotice {
            todo: "wait for the usage limit of claude-code to reset, or raise it".to_owned(),
            retry: wf_daemon::Retry::At(11 * 3_600_000),
            blocked: "its agents do not start until then".to_owned(),
            since_ms: 8 * 3_600_000,
            said: wf_daemon::Said::Error(
                "You've hit your limit, it resets at nine tomorrow".to_owned(),
            ),
        },
    }];
    let mut app = App::new(snapshot, TimeZone::UTC);
    app.resize(120, 24);
    let shown = screen(&mut app, 120, 24);
    assert!(shown.contains("1970-01-01 08:00 (2h00m ago)"), "{shown}");
    assert!(
        shown.contains("tried again at 1970-01-01 11:00 (in 1h00m)"),
        "{shown}"
    );
    assert!(shown.contains("resets at nine tomorrow"), "{shown}");
}

#[test]
fn a_hold_on_the_workforce_or_this_device_shows_as_a_line_above_the_tabs() {
    let since = |ago_ms: u64| jiff::Timestamp::from_millisecond((NOW_MS - ago_ms) as i64).unwrap();
    let mut app = App::new(
        Snapshot {
            holds: vec![
                HoldView {
                    id: "h1".to_owned(),
                    scope: HoldScopeView::Workforce,
                    by: "@ada".to_owned(),
                    since: since(2 * 60 * 60 * 1000),
                    note: Some("the release is cut".to_owned()),
                },
                HoldView {
                    id: "h2".to_owned(),
                    scope: HoldScopeView::Device {
                        device: "k3f9".to_owned(),
                        name: "laptop".to_owned(),
                    },
                    by: "@ada".to_owned(),
                    since: since(5 * 60 * 1000),
                    note: None,
                },
            ],
            ..snapshot()
        },
        TimeZone::UTC,
    );
    let shown = screen(&mut app, 170, 10);
    let lines: Vec<&str> = shown.lines().collect();
    assert!(
        lines[0].contains(
            "⏸ the workforce held by @ada for 2h00m (`wf resume` lifts it): the release is cut · device laptop held by @ada for 5m (`wf resume --device laptop` lifts it)"
        ),
        "{shown}"
    );
    assert!(lines[1].contains("workforce"), "the tabs below it: {shown}");

    let mut app = App::new(snapshot(), TimeZone::UTC);
    let shown = screen(&mut app, 100, 10);
    assert!(!shown.contains('⏸'), "{shown}");
}
