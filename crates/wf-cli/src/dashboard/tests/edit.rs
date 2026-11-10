//! Dashboard tests: editing the fields of an item in place, from the keys to the edit written.

use super::support::*;
use crate::dashboard::act;
use crate::dashboard::app::{App, Choice, Effect, Field, Prompt, Status};
use crate::view::{ItemGroup, ItemSummary};
use ratatui::crossterm::event::KeyCode;
use wf_core::crdt::SetChange;
use wf_core::event::{Change, EventBody, ItemEdited};
use wf_core::id::HashId;
use wf_core::id::ItemId;
use wf_core::item::{Item, ItemEntry, ItemState, Priority};
use wf_core::name::{Label, LaneName};
use wf_core::state::State;
use wf_core::testing::{Fixture, create, define_agent_with, edit, moved, start_session};

/// A workforce with `#dashboard`, labelled `ui`, another item labelled `cli`, a coder with `rust`
/// in the default lane and an agent with `gpu` in the lane `meta`; and the dashboard on its Items
/// tab with `#dashboard` selected.
struct Workforce {
    fixture: Fixture,
    state: State,
    item: ItemId,
    app: App,
}

impl Workforce {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut apply = |body| fixture.apply(&mut state, 0, 1_000, body);
        apply(agent_in("coder", "default", "rust"));
        apply(agent_in("renderer", "meta", "gpu"));
        let item: ItemId = apply(create("task", "Dashboard")).id().into();
        apply(edit(item, Change::Labels(SetChange::Add(label("ui")))));
        let other: ItemId = apply(create("task", "Other")).id().into();
        apply(edit(other, Change::Labels(SetChange::Add(label("cli")))));
        let mut app = app();
        press(&mut app, KeyCode::Char('2'));
        let mut snapshot = snapshot();
        snapshot.items = vec![ItemGroup {
            group: "open".to_owned(),
            items: vec![ItemSummary {
                id: item,
                ..item_row(4, "Dashboard", ItemState::Open)
            }],
        }];
        app.refresh(snapshot);
        Self {
            fixture,
            state,
            item,
            app,
        }
    }

    /// Presses `code`, and carries out what it asks as the loop does: opens what it asks for, or
    /// writes the events of the change, which it returns.
    fn press(&mut self, code: KeyCode) -> Vec<EventBody> {
        match press(&mut self.app, code) {
            Some(effect) => self.carry_out(effect),
            None => Vec::new(),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the keys of these tests ask only for edits"
    )]
    fn carry_out(&mut self, effect: Effect) -> Vec<EventBody> {
        match effect {
            Effect::ChooseField { items } => {
                let menu = act::fields(&self.state, &items).unwrap();
                self.app.ask(Prompt::Choose(menu));
                Vec::new()
            }
            Effect::Edit { items, field } => {
                match act::asked(&self.state, &items, field) {
                    Ok(prompt) => self.app.ask(prompt.expect("a field asked for in place")),
                    Err(error) => self.app.action_failed(&error, 2_000),
                }
                Vec::new()
            }
            Effect::Change { items, change } => {
                let mut written = Vec::new();
                let mut fates = Vec::new();
                for item in &items {
                    let fate = match act::change_event(&self.state, *item, &change) {
                        Ok(body) => {
                            self.fixture.apply(&mut self.state, 0, 2_000, body.clone());
                            written.push(body);
                            act::Fate::Changed
                        }
                        Err(why) => act::Fate::Skipped(why),
                    };
                    fates.push((*item, fate));
                }
                match act::summary(&change, fates) {
                    Ok(what) => self.app.changed(&items, what, 2_000),
                    Err(error) => self.app.action_failed(&error, 2_000),
                }
                written
            }
            other => panic!("not an edit: {other:?}"),
        }
    }

    fn live(&self) -> &Item {
        match self.state.item(self.item) {
            Some(ItemEntry::Live(item)) => item,
            other => panic!("not live: {other:?}"),
        }
    }

    fn labels(&self) -> Vec<String> {
        self.live()
            .labels()
            .values()
            .map(ToString::to_string)
            .collect()
    }
}

/// [`Workforce::new`] with three more items listed after `#dashboard`, which is open: `draft`, a
/// task in draft; `held`, a task a session of the coder works on; and `decision`, of a type
/// with no priority that is never open. All four marked.
fn marked() -> (Workforce, [ItemId; 4]) {
    let mut workforce = Workforce::new();
    let mut apply = |body| {
        workforce
            .fixture
            .apply(&mut workforce.state, 0, 1_000, body)
    };
    let draft: ItemId = apply(create("task", "Draft")).id().into();
    apply(moved(draft, ItemState::Draft));
    let held: ItemId = apply(create("task", "Held")).id().into();
    apply(start_session("coder", held));
    apply(moved(held, ItemState::Active));
    let decision: ItemId = apply(create("decision", "Decision")).id().into();
    let items = [workforce.item, draft, held, decision];
    let mut snapshot = snapshot();
    snapshot.items = vec![ItemGroup {
        group: "open".to_owned(),
        items: items
            .iter()
            .map(|id| ItemSummary {
                id: *id,
                ..item_row(4, "Item", ItemState::Open)
            })
            .collect(),
    }];
    workforce.app.refresh(snapshot);
    for key in ['J', 'J', 'J'] {
        workforce.press(KeyCode::Char(key));
    }
    assert_eq!(workforce.app.marked_items(), items);
    (workforce, items)
}

fn name(item: ItemId) -> String {
    format!("#{}", item.short())
}

/// What the status line says the action did.
fn did(app: &App) -> String {
    match &app.status {
        Some(Status::Done { what, .. }) => what.clone(),
        other => panic!("nothing done: {other:?}"),
    }
}

fn agent_in(name: &str, lane: &str, capability: &str) -> EventBody {
    let EventBody::AgentDefined(mut defined) = define_agent_with(name, &[capability]) else {
        unreachable!("`define_agent_with` makes an `AgentDefined`")
    };
    defined.lanes = vec![LaneName::new(lane).unwrap()];
    EventBody::AgentDefined(defined)
}

fn label(name: &str) -> Label {
    Label::new(name).unwrap()
}

#[test]
fn e_4_and_a_pick_write_the_lane_change() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    insta::assert_snapshot!("edit_menu", screen(&mut workforce.app, 60, 16));
    assert!(workforce.press(KeyCode::Char('4')).is_empty());
    let screen = screen(&mut workforce.app, 60, 16);
    assert!(screen.contains("lane of #"), "{screen}");
    // It starts on the lane the item is in, of its type.
    assert!(screen.contains("▐default▌"), "{screen}");
    workforce.press(KeyCode::Char('j'));
    let written = workforce.press(KeyCode::Enter);
    let meta = LaneName::new("meta").unwrap();
    assert_eq!(
        written,
        [EventBody::ItemEdited(ItemEdited {
            item: workforce.item,
            changes: vec![Change::Lane(Some(meta.clone()))],
        })]
    );
    assert_eq!(workforce.live().lane(), Some(&meta));
    assert!(workforce.app.prompt.is_none());
}

#[test]
fn the_edit_menu_picks_with_j_k_and_enter_and_with_a_click_and_esc_closes_it() {
    let mut workforce = Workforce::new();
    let item = workforce.item;
    workforce.press(KeyCode::Char('E'));
    press(&mut workforce.app, KeyCode::Char('j'));
    press(&mut workforce.app, KeyCode::Char('j'));
    assert_eq!(
        press(&mut workforce.app, KeyCode::Enter),
        Some(Effect::Edit {
            items: vec![item],
            field: Field::Priority
        })
    );
    workforce.press(KeyCode::Char('E'));
    let (column, row) = find(&mut workforce.app, 60, 16, "review");
    assert_eq!(
        workforce.app.click(column, row),
        Some(Effect::Edit {
            items: vec![item],
            field: Field::Review
        })
    );
    assert!(workforce.app.prompt.is_none());
    workforce.press(KeyCode::Char('E'));
    assert_eq!(press(&mut workforce.app, KeyCode::Esc), None);
    assert!(workforce.app.prompt.is_none());
    // The first line is the editor, as `e` is.
    workforce.press(KeyCode::Char('E'));
    assert_eq!(
        press(&mut workforce.app, KeyCode::Char('1')),
        Some(Effect::Edit {
            items: vec![item],
            field: Field::Text
        })
    );
}

#[test]
fn e_m_and_p_act_on_the_item_at_once_and_p_pages_a_diff() {
    let mut workforce = Workforce::new();
    let item = workforce.item;
    for (key, field) in [
        ('e', Field::Text),
        ('m', Field::State),
        ('p', Field::Priority),
    ] {
        assert_eq!(
            press(&mut workforce.app, KeyCode::Char(key)),
            Some(Effect::Edit {
                items: vec![item],
                field
            })
        );
    }
    let mut app = diff_app();
    assert_eq!(
        press(&mut app, KeyCode::Char('p')),
        Some(Effect::PageDiff {
            item: ItemId::from_bytes([3; 32])
        })
    );
}

#[test]
fn p_writes_the_priority_starting_on_the_current_one() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('p'));
    let Some(Prompt::Choose(choice @ Choice::Priority { .. })) = &workforce.app.prompt else {
        panic!("no choice of priorities: {:?}", workforce.app.prompt);
    };
    assert_eq!(choice.index(), 2, "a task starts on P2");
    insta::assert_snapshot!("choose_priority", screen(&mut workforce.app, 60, 14));
    workforce.press(KeyCode::Char('k'));
    let written = workforce.press(KeyCode::Enter);
    assert_eq!(
        written,
        [EventBody::ItemEdited(ItemEdited {
            item: workforce.item,
            changes: vec![Change::Priority(Some(Priority::P1))],
        })]
    );
    assert_eq!(workforce.live().priority(), Some(Priority::P1));
}

#[test]
fn review_and_recovery_offer_the_types_level() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('5'));
    let screen = screen(&mut workforce.app, 60, 16);
    assert!(screen.contains("▐the type's: "), "{screen}");
    workforce.press(KeyCode::Char('j'));
    let [EventBody::ItemEdited(edited)] = &workforce.press(KeyCode::Enter)[..] else {
        panic!("nothing written");
    };
    assert!(matches!(edited.changes[..], [Change::ReviewLevel(Some(_))]));
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('5'));
    workforce.press(KeyCode::Char('k'));
    let written = workforce.press(KeyCode::Enter);
    assert_eq!(
        written,
        [EventBody::ItemEdited(ItemEdited {
            item: workforce.item,
            changes: vec![Change::ReviewLevel(None)],
        })],
        "the first is the type's"
    );
    assert_eq!(workforce.live().review_level(), None);
}

#[test]
fn the_set_input_marks_unmarks_and_creates_labels_and_applies_them_as_one_edit() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('7'));
    insta::assert_snapshot!("set_labels", screen(&mut workforce.app, 60, 12));
    // A value found is marked, and the search cleared for the next.
    type_text(&mut workforce.app, "cl");
    let found = screen(&mut workforce.app, 60, 12);
    assert!(!found.contains("[x] ui"), "typing searches: {found}");
    assert_eq!(workforce.press(KeyCode::Enter), [], "enter marks cli");
    let marked = screen(&mut workforce.app, 60, 12);
    assert!(
        marked.contains("[x] cli") && marked.contains("[x] ui"),
        "{marked}"
    );
    // A value the item holds is unmarked; the arrows select among those found.
    type_text(&mut workforce.app, "i");
    workforce.press(KeyCode::Down);
    assert_eq!(workforce.press(KeyCode::Enter), [], "enter unmarks ui");
    assert!(screen(&mut workforce.app, 60, 12).contains("[ ] ui"));
    // Text that finds no value is created, marked; letters are text, not moves.
    type_text(&mut workforce.app, "jk");
    let create = screen(&mut workforce.app, 60, 12);
    assert!(create.contains("+ create \"jk\""), "{create}");
    assert_eq!(workforce.press(KeyCode::Enter), [], "enter creates jk");
    assert!(screen(&mut workforce.app, 60, 12).contains("[x] jk"));
    // A value that is not one says why, and is not created.
    type_text(&mut workforce.app, "Not A Label");
    assert_eq!(workforce.press(KeyCode::Enter), []);
    assert!(matches!(
        workforce.app.status,
        Some(Status::ActionFailed { .. })
    ));
    for _ in 0.."Not A Label".len() {
        workforce.press(KeyCode::Backspace);
    }
    let [EventBody::ItemEdited(edited)] = &workforce.press(KeyCode::Enter)[..] else {
        panic!("enter with no text writes nothing");
    };
    assert_eq!(edited.item, workforce.item);
    assert!(matches!(
        &edited.changes[..],
        [
            Change::Labels(SetChange::Add(cli)),
            Change::Labels(SetChange::Remove { value: ui, .. }),
            Change::Labels(SetChange::Add(jk)),
        ] if *cli == label("cli") && *ui == label("ui") && *jk == label("jk")
    ));
    assert!(workforce.app.prompt.is_none());
    assert_eq!(workforce.labels(), ["cli", "jk"]);
}

#[test]
fn the_set_input_creates_a_value_that_is_part_of_another() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('7'));
    type_text(&mut workforce.app, "c");
    // `cli`, then `c` to create.
    workforce.press(KeyCode::Down);
    workforce.press(KeyCode::Enter);
    let [EventBody::ItemEdited(edited)] = &workforce.press(KeyCode::Enter)[..] else {
        panic!("nothing written");
    };
    assert!(matches!(
        &edited.changes[..],
        [Change::Labels(SetChange::Add(c))] if *c == label("c")
    ));
}

#[test]
fn the_set_input_changes_nothing_on_esc() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('7'));
    type_text(&mut workforce.app, "cli");
    workforce.press(KeyCode::Enter);
    type_text(&mut workforce.app, "new");
    workforce.press(KeyCode::Enter);
    assert_eq!(workforce.press(KeyCode::Esc), []);
    assert!(workforce.app.prompt.is_none());
    assert_eq!(workforce.labels(), ["ui"]);
}

#[test]
fn a_requirement_no_agent_of_the_lane_has_is_marked() {
    let mut workforce = Workforce::new();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('8'));
    let drawn = Drawn::of(&mut workforce.app, 70, 12);
    let line = |value: &str| {
        drawn
            .lines()
            .into_iter()
            .find(|line| line.contains(value))
            .unwrap_or_else(|| panic!("{value} is not listed"))
    };
    assert!(line("[ ] gpu").contains("no agent of its lane has it"));
    assert!(!line("[ ] rust").contains("no agent"));
    // A requirement to create is marked as it is typed.
    type_text(&mut workforce.app, "linux");
    let screen = screen(&mut workforce.app, 70, 12);
    assert!(
        screen.contains("+ create \"linux\"▌  no agent of its lane has it"),
        "{screen}"
    );
    workforce.press(KeyCode::Enter);
    let written = workforce.press(KeyCode::Enter);
    assert!(matches!(
        &written[..],
        [EventBody::ItemEdited(ItemEdited { changes, .. })]
            if matches!(&changes[..], [Change::Requires(SetChange::Add(_))])
    ));
}

#[test]
fn m_moves_the_marked_items_that_can_take_the_state_and_skips_the_others() {
    let (mut workforce, [dashboard, draft, held, decision]) = marked();
    workforce.press(KeyCode::Char('m'));
    let Some(Prompt::Choose(Choice::State { states, .. })) = &workforce.app.prompt else {
        panic!("no choice of states: {:?}", workforce.app.prompt);
    };
    // What any of them can take: the draft can be opened, the dashboard drafted.
    assert_eq!(
        states,
        &[
            ItemState::Draft,
            ItemState::Open,
            ItemState::Done,
            ItemState::Cancelled
        ]
    );
    assert!(screen(&mut workforce.app, 60, 14).contains("move 4 items to"));
    workforce.press(KeyCode::Char('j'));
    let written = workforce.press(KeyCode::Enter);
    assert_eq!(
        written,
        [EventBody::ItemMoved(wf_core::event::ItemMoved {
            item: draft,
            to: ItemState::Open,
            by_session: None,
            because: None,
        })]
    );
    assert_eq!(
        did(&workforce.app),
        format!(
            "moved {} to open; skipped {} (already open), {} (held by a session), {} (a \
             decision is never open)",
            name(draft),
            name(dashboard),
            name(held),
            name(decision)
        )
    );
    assert!(
        workforce.app.marked_items().is_empty(),
        "the marks go once it ran, skips and all"
    );
}

#[test]
fn p_sets_the_priority_of_each_marked_item_with_an_event_each() {
    let (mut workforce, [dashboard, draft, held, decision]) = marked();
    workforce.press(KeyCode::Char('p'));
    let Some(Prompt::Choose(choice @ Choice::Priority { .. })) = &workforce.app.prompt else {
        panic!("no choice of priorities: {:?}", workforce.app.prompt);
    };
    assert_eq!(choice.index(), 2, "the tasks all have P2");
    workforce.press(KeyCode::Char('k'));
    let written = workforce.press(KeyCode::Enter);
    let set_p1 = |item| {
        EventBody::ItemEdited(ItemEdited {
            item,
            changes: vec![Change::Priority(Some(Priority::P1))],
        })
    };
    assert_eq!(written, [set_p1(dashboard), set_p1(draft), set_p1(held)]);
    assert_eq!(
        did(&workforce.app),
        format!(
            "set the priority of 3 to P1; skipped {} (a decision has no priority)",
            name(decision)
        )
    );
    // Those already there are skipped.
    let (mut workforce, _) = marked();
    workforce.press(KeyCode::Char('p'));
    let written = workforce.press(KeyCode::Enter);
    assert!(written.is_empty());
    assert!(did(&workforce.app).starts_with("set the priority of none to P2; skipped"));
}

#[test]
fn the_edit_menu_of_marked_items_has_no_title_and_says_where_they_differ() {
    let (mut workforce, items) = marked();
    workforce.press(KeyCode::Char('E'));
    let screen = screen(&mut workforce.app, 60, 16);
    assert!(screen.contains("edit 4 items"), "{screen}");
    assert!(!screen.contains("title, body"), "{screen}");
    let Some(Prompt::Choose(Choice::Field { fields, .. })) = &workforce.app.prompt else {
        panic!("no edit menu");
    };
    let value = |field| {
        fields
            .iter()
            .find(|(each, _)| *each == field)
            .map(|(_, value)| value.as_str())
    };
    assert_eq!(value(Field::State), Some("differs"));
    assert_eq!(
        value(Field::Lane),
        Some("differs"),
        "the decision's is its type's"
    );
    // Without the decision, under the cursor, the tasks share their type's lane.
    workforce.press(KeyCode::Esc);
    workforce.press(KeyCode::Char(' '));
    workforce.press(KeyCode::Char('E'));
    let Some(Prompt::Choose(Choice::Field { fields, .. })) = &workforce.app.prompt else {
        panic!("no edit menu");
    };
    assert!(
        fields.contains(&(Field::Lane, "default (task's)".to_owned())),
        "{fields:?}"
    );
    workforce.press(KeyCode::Esc);
    workforce.press(KeyCode::Char(' '));
    workforce.press(KeyCode::Char('E'));
    // 3 is the lane: each item gets it, as none is in it.
    workforce.press(KeyCode::Char('3'));
    workforce.press(KeyCode::Char('j'));
    let written = workforce.press(KeyCode::Enter);
    let meta = LaneName::new("meta").unwrap();
    assert_eq!(written.len(), 4);
    for (event, item) in written.iter().zip(items) {
        assert_eq!(
            *event,
            EventBody::ItemEdited(ItemEdited {
                item,
                changes: vec![Change::Lane(Some(meta.clone()))],
            })
        );
    }
    assert_eq!(did(&workforce.app), "moved 4 to the lane meta");
}

#[test]
fn review_and_recovery_of_marked_items_of_different_types_offer_each_ones_type() {
    let (mut workforce, [.., decision]) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('4'));
    let screen = screen(&mut workforce.app, 60, 16);
    assert!(screen.contains("review of 4 items"), "{screen}");
    assert!(screen.contains("each one's type's"), "{screen}");
    // Back to the type's: only the decision has a level of its own to drop.
    workforce.press(KeyCode::Esc);
    let (mut workforce, _) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('5'));
    workforce.press(KeyCode::Char('j'));
    let written = workforce.press(KeyCode::Enter);
    assert_eq!(written.len(), 4);
    assert!(
        written.iter().any(|event| matches!(
            event,
            EventBody::ItemEdited(ItemEdited { item, .. }) if *item == decision
        )),
        "a decision has its recovery too"
    );
}

#[test]
fn esc_in_a_choice_for_the_marked_items_keeps_the_marks() {
    let (mut workforce, items) = marked();
    workforce.press(KeyCode::Char('m'));
    assert!(workforce.press(KeyCode::Esc).is_empty());
    assert!(workforce.app.prompt.is_none());
    assert_eq!(workforce.app.marked_items(), items);
}

/// The labels an event gives to or takes from its item: `+cli`, `-ui`.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "these tests change only sets"
)]
fn label_changes(event: &EventBody) -> (ItemId, Vec<String>) {
    let EventBody::ItemEdited(ItemEdited { item, changes }) = event else {
        panic!("not an edit: {event:?}");
    };
    let changes = changes
        .iter()
        .map(|change| match change {
            Change::Labels(SetChange::Add(label)) => format!("+{label}"),
            Change::Labels(SetChange::Remove { value, .. }) => format!("-{value}"),
            Change::Requires(SetChange::Add(requirement)) => format!("+{requirement}"),
            other => panic!("not a change of a set: {other:?}"),
        })
        .collect();
    (*item, changes)
}

#[test]
fn the_labels_of_marked_items_show_on_all_on_some_or_on_none_and_each_gets_only_what_changed() {
    let (mut workforce, [dashboard, draft, held, decision]) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('6'));
    let shown = screen(&mut workforce.app, 60, 14);
    assert!(shown.contains("labels of 4 items"), "{shown}");
    assert!(
        shown.contains("[-] ui"),
        "only the dashboard has it: {shown}"
    );
    assert!(shown.contains("[ ] cli"), "{shown}");
    type_text(&mut workforce.app, "cli");
    workforce.press(KeyCode::Enter);
    assert!(screen(&mut workforce.app, 60, 14).contains("[x] cli"));
    let written = workforce.press(KeyCode::Enter);
    let changes: Vec<_> = written.iter().map(label_changes).collect();
    // The dashboard keeps `ui`, untouched; nobody gets it.
    let add_cli = || vec!["+cli".to_owned()];
    assert_eq!(
        changes,
        [
            (dashboard, add_cli()),
            (draft, add_cli()),
            (held, add_cli()),
            (decision, add_cli())
        ]
    );
    assert_eq!(did(&workforce.app), "changed the labels of 4");
    assert!(workforce.app.marked_items().is_empty());
}

#[test]
fn a_label_on_some_goes_on_all_then_off_all_then_back_as_each_had_it() {
    let (mut workforce, [dashboard, draft, held, decision]) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('6'));
    let toggle_ui = |workforce: &mut Workforce| {
        type_text(&mut workforce.app, "ui");
        workforce.press(KeyCode::Enter);
        screen(&mut workforce.app, 60, 14)
    };
    assert!(toggle_ui(&mut workforce).contains("[x] ui"));
    assert!(toggle_ui(&mut workforce).contains("[ ] ui"));
    assert!(toggle_ui(&mut workforce).contains("[-] ui"));
    assert_eq!(workforce.press(KeyCode::Enter), [], "back as they were");
    // Off all: only the dashboard had it to lose.
    let (mut workforce, _) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('6'));
    toggle_ui(&mut workforce);
    toggle_ui(&mut workforce);
    let written = workforce.press(KeyCode::Enter);
    let changes: Vec<_> = written.iter().map(label_changes).collect();
    assert_eq!(changes, [(dashboard, vec!["-ui".to_owned()])]);
    assert!(workforce.labels().is_empty());
    let so = "its labels are so already";
    assert_eq!(
        did(&workforce.app),
        format!(
            "changed the labels of {}; skipped {} ({so}), {} ({so}), {} ({so})",
            name(dashboard),
            name(draft),
            name(held),
            name(decision)
        )
    );
}

#[test]
fn a_requirement_set_on_marked_items_skips_those_whose_type_has_none() {
    let (mut workforce, [dashboard, draft, held, decision]) = marked();
    workforce.press(KeyCode::Char('E'));
    workforce.press(KeyCode::Char('7'));
    let shown = screen(&mut workforce.app, 70, 14);
    assert!(shown.contains("requires of 4 items"), "{shown}");
    type_text(&mut workforce.app, "rust");
    workforce.press(KeyCode::Enter);
    let written = workforce.press(KeyCode::Enter);
    let changes: Vec<_> = written.iter().map(label_changes).collect();
    let add_rust = || vec!["+rust".to_owned()];
    assert_eq!(
        changes,
        [
            (dashboard, add_rust()),
            (draft, add_rust()),
            (held, add_rust())
        ]
    );
    assert_eq!(
        did(&workforce.app),
        format!(
            "changed the requirements of 3; skipped {} (a decision has no requirements)",
            name(decision)
        )
    );
}
