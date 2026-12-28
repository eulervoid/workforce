//! Dashboard tests: tasks grouped by bundle, and the keys on a bundle's row.

use std::collections::BTreeMap;

use super::support::*;
use crate::cli::TaskGrouping;
use crate::dashboard::act;
use crate::dashboard::app::{App, BundleField, Effect, ItemRow, NowRow, Prompt};
use crate::dashboard::snapshot::{Detail, InView, Snapshot, Sources};
use crate::theme;
use crate::view::{BundleRefView, BundleSummary, ProgressView, StepsView, TaskGroup, TaskSummary};
use ratatui::crossterm::event::KeyCode;
use ratatui::style::{Color, Style};
use wf_core::event::{
    BundleChange, BundleCreated, BundleEdited, BundleMoved, Change, EventBody, ItemRef,
};
use wf_core::graph::{HeldBy, Readiness};
use wf_core::id::{BundleId, CommentId, HashId, SessionId, TaskId};
use wf_core::identity::Actor;
use wf_core::inbox::Unread;
use wf_core::item::{BundleState, Priority};
use wf_core::shown::ShownState;
use wf_core::state::{State, Trust};
use wf_core::testing::{
    Fixture, comment, create, create_bundle, define_agent, edit, start_session,
};

fn bundle_id(seed: u8) -> BundleId {
    BundleId::from_bytes([seed; 32])
}

fn task_id(seed: u8) -> TaskId {
    TaskId::from_bytes([seed; 32])
}

fn bundle(
    seed: u8,
    title: &str,
    state: BundleState,
    priority: Option<Priority>,
    tasks: &[(ShownState, usize)],
) -> BundleSummary {
    BundleSummary {
        id: bundle_id(seed),
        title: title.to_owned(),
        state,
        priority,
        target: None,
        progress: ProgressView {
            tasks: tasks.iter().copied().collect::<BTreeMap<_, _>>(),
            steps: None,
        },
        archived: false,
    }
}

fn in_bundle(task: TaskSummary, bundle: &BundleSummary) -> TaskSummary {
    TaskSummary {
        bundle: Some(BundleRefView {
            id: bundle.id,
            title: bundle.title.clone(),
            state: bundle.state,
            priority: bundle.priority,
        }),
        ..task
    }
}

/// Three bundles: `Several principals`, open, with a done task and two open ones listed; `Plan for
/// later`, a draft holding its one task; `Empty`, open without tasks. And a task in no bundle.
fn with_bundles() -> Snapshot {
    let principals = bundle(
        40,
        "Several principals",
        BundleState::Open,
        Some(Priority::P1),
        &[(ShownState::Open, 2), (ShownState::Done, 1)],
    );
    let later = bundle(
        41,
        "Plan for later",
        BundleState::Draft,
        Some(Priority::P2),
        &[(ShownState::Open, 1)],
    );
    let empty = bundle(42, "Empty", BundleState::Open, None, &[]);
    let mut snapshot = snapshot();
    snapshot.items = vec![TaskGroup {
        group: "unused while grouped by bundle".to_owned(),
        tasks: vec![
            TaskSummary {
                priority: Some(Priority::P1),
                readiness: Some(Readiness::Ready),
                ..in_bundle(item_row(4, "Dashboard", ShownState::Open), &principals)
            },
            TaskSummary {
                readiness: Some(Readiness::Blocked),
                ..in_bundle(
                    item_row(5, "Session subscription", ShownState::Open),
                    &principals,
                )
            },
            TaskSummary {
                readiness: Some(Readiness::Held(HeldBy::Bundle(later.id))),
                ..in_bundle(item_row(6, "Write the plan", ShownState::Open), &later)
            },
            TaskSummary {
                readiness: Some(Readiness::Ready),
                ..item_row(7, "Loose task", ShownState::Open)
            },
        ],
    }];
    snapshot.bundles = vec![principals, later, empty];
    snapshot
}

/// The dashboard on the Tasks tab, grouped by bundle.
fn bundles_app() -> App {
    let mut app = app();
    press(&mut app, KeyCode::Char('2'));
    press(&mut app, KeyCode::Char('o'));
    assert_eq!(
        task_listing(&app).map(|listing| listing.grouping),
        Some(TaskGrouping::Bundle)
    );
    app.refresh(with_bundles());
    app
}

#[test]
fn grouped_by_bundle_each_bundle_is_a_row_above_its_tasks_and_tasks_without_one_come_last() {
    let mut app = bundles_app();
    assert_eq!(
        app.item_rows(),
        vec![
            ItemRow::Bundle(bundle_id(40)),
            ItemRow::Task(task_id(4)),
            ItemRow::Task(task_id(5)),
            ItemRow::Bundle(bundle_id(41)),
            ItemRow::Task(task_id(6)),
            ItemRow::Bundle(bundle_id(42)),
            ItemRow::Task(task_id(7)),
        ]
    );
    insta::assert_snapshot!("bundles", screen(&mut app, 72, 20));
}

/// The part of a bar that a test expects: how many cells, and of which state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cells {
    Of(ShownState, usize),
    /// The tasks that are open or draft.
    Left(usize),
}

/// Asserts that the row of a bundle with `tasks` shows `count` and then a bar of `expected`, each
/// cell in its symbol and colour.
#[track_caller]
fn assert_bar(tasks: &[(ShownState, usize)], count: &str, expected: &[Cells]) {
    let mut app = bundles_app();
    let mut snapshot = with_bundles();
    // The second bundle, as the first is selected and drawn in bold on the accent.
    snapshot.bundles[1].progress.tasks = tasks.iter().copied().collect();
    app.refresh(snapshot);
    let drawn = Drawn::of(&mut app, 72, 20);
    let (_, row) = drawn.find("Plan for later");
    let line = &drawn.lines()[usize::from(row)];

    let mut bar = String::new();
    let mut looks = Vec::new();
    for part in expected {
        let (symbol, style, cells) = match *part {
            Cells::Of(state, cells) => ("━", theme::state(state), cells),
            Cells::Left(cells) => ("─", theme::text_dimmed(), cells),
        };
        bar.push_str(&symbol.repeat(cells));
        looks.extend(std::iter::repeat_n(Style::from(style), cells));
    }
    assert!(
        line.ends_with(&format!(" draft {count} {bar} P2 ")),
        "{tasks:?} is not {count} {bar}: {line}"
    );
    let (start, _) = drawn.find(&format!("{bar} P2"));
    for (column, look) in (start..).zip(looks) {
        let style = drawn.style_at(column, row);
        assert_eq!(
            (
                style.fg.filter(|fg| *fg != Color::Reset),
                style.add_modifier
            ),
            (look.fg, look.add_modifier),
            "{tasks:?}, column {column}: {line}"
        );
    }
    let (count_start, _) = drawn.find(count);
    assert_eq!(
        drawn.style_at(count_start, row).add_modifier,
        Style::from(theme::text_dimmed()).add_modifier
    );
}

#[test]
fn the_bar_of_a_bundle_shares_its_cells_out_by_the_states_of_its_tasks() {
    use Cells::{Left, Of};
    use ShownState::{Active, Cancelled, Done, Draft, Merging, Open, Review};

    assert_bar(
        &[(Done, 8), (Active, 4), (Open, 5)],
        "8/17",
        &[Of(Done, 5), Of(Active, 2), Left(3)],
    );
    // Nothing finished; open and draft are one part.
    assert_bar(&[(Open, 3), (Draft, 4)], "0/7", &[Left(10)]);
    // Approved work is a part of its own, between what is finished and what is in review.
    assert_bar(
        &[(Review, 1), (Merging, 1), (Done, 2)],
        "2/4",
        &[Of(Done, 5), Of(Merging, 2), Of(Review, 3)],
    );
    // Everything finished.
    assert_bar(&[(Done, 7)], "7/7", &[Of(Done, 10)]);
    assert_bar(
        &[(Done, 3), (Cancelled, 1)],
        "4/4",
        &[Of(Done, 7), Of(Cancelled, 3)],
    );
    // Every state at once, in the order of the bar.
    assert_bar(
        &[
            (Draft, 1),
            (Open, 1),
            (Active, 2),
            (Review, 2),
            (Done, 2),
            (Cancelled, 2),
        ],
        "4/10",
        &[
            Of(Done, 2),
            Of(Cancelled, 2),
            Of(Review, 2),
            Of(Active, 2),
            Left(2),
        ],
    );
}

#[test]
fn one_task_of_many_still_has_a_cell_in_the_bar_of_its_bundle() {
    use Cells::{Left, Of};
    use ShownState::{Active, Cancelled, Done, Open, Review};

    assert_bar(
        &[(Done, 1), (Review, 1), (Active, 1), (Open, 9)],
        "1/12",
        &[Of(Done, 1), Of(Review, 1), Of(Active, 1), Left(7)],
    );
    assert_bar(&[(Done, 99), (Open, 1)], "99/100", &[Of(Done, 9), Left(1)]);
    assert_bar(
        &[
            (Done, 96),
            (Cancelled, 1),
            (Review, 1),
            (Active, 1),
            (Open, 1),
        ],
        "97/100",
        &[
            Of(Done, 6),
            Of(Cancelled, 1),
            Of(Review, 1),
            Of(Active, 1),
            Left(1),
        ],
    );
}

#[test]
fn a_held_task_says_what_holds_it() {
    let mut app = bundles_app();
    let shown = screen(&mut app, 72, 20);
    let line = shown
        .lines()
        .find(|line| line.contains("Write the plan"))
        .unwrap();
    assert!(line.contains("held: bundle draft"), "{line}");
}

#[test]
fn a_filter_leaves_out_the_bundles_without_a_task_that_passes() {
    let mut app = bundles_app();
    press(&mut app, KeyCode::Char('F'));
    assert_eq!(
        app.item_rows(),
        vec![
            ItemRow::Bundle(bundle_id(40)),
            ItemRow::Task(task_id(4)),
            ItemRow::Task(task_id(7)),
        ]
    );
}

#[test]
fn space_marks_tasks_and_passes_over_bundles() {
    let mut app = bundles_app();
    // The cursor starts on the first bundle, which is not marked.
    press(&mut app, KeyCode::Char(' '));
    assert!(app.marked_tasks().is_empty());
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    press(&mut app, KeyCode::Char('J'));
    assert_eq!(app.marked_tasks(), vec![task_id(4), task_id(5)]);
}

/// A workforce with the bundle `Several principals`, open at `P2`, and the task `Member
/// invites` in it; and the dashboard on its Tasks tab, grouped by bundle, with the bundle
/// selected.
struct Planned {
    fixture: Fixture,
    state: State,
    bundle: BundleId,
    task: TaskId,
    app: App,
}

impl Planned {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let mut apply = |body| fixture.apply(&mut state, 0, 1_000, body);
        let bundle: BundleId = apply(EventBody::BundleCreated(BundleCreated {
            title: "Several principals".to_owned(),
            body: String::new(),
            priority: Some(Priority::P2),
            target: None,
            state: BundleState::Open,
        }))
        .id()
        .into();
        let task: TaskId = apply(create("Member invites")).id().into();
        apply(edit(task, Change::Bundle(Some(bundle))));
        let mut app = app();
        press(&mut app, KeyCode::Char('2'));
        press(&mut app, KeyCode::Char('o'));
        let mut planned = Self {
            fixture,
            state,
            bundle,
            task,
            app,
        };
        planned.refresh();
        planned
    }

    /// Takes what the dashboard wants of the state, as the loop does.
    fn refresh(&mut self) {
        let graph = self.state.dependency_graph();
        let inbox = self.state.inbox(self.fixture.founder.key());
        let sources = Sources {
            removed_by: None,
            state: &self.state,
            graph: &graph,
            inbox: &inbox,
            detail_events: &[],
            comment_texts: &Default::default(),
            event: &|_| None,
            own: self.fixture.devices[0].key(),
            merges: &[],
            machine_faults: &Default::default(),
            now_ms: NOW_MS,
            detail_width: 80,
        };
        let snapshot = Snapshot::take(&sources, &[], &[], None, Vec::new(), self.app.wanted());
        self.app.refresh(snapshot);
    }

    /// Presses `code`, and carries out what it asks as the loop does, but for `$EDITOR`: opens
    /// what it asks for, or writes the event, which it returns.
    fn press(&mut self, code: KeyCode) -> Option<EventBody> {
        let effect = press(&mut self.app, code)?;
        self.carry_out(effect)
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the keys of these tests ask only for these"
    )]
    fn carry_out(&mut self, effect: Effect) -> Option<EventBody> {
        let event = match effect {
            Effect::ChooseBundleField { bundle } => {
                let menu = act::bundle_fields(&self.state, bundle).unwrap();
                self.app.ask(Prompt::Choose(menu));
                return None;
            }
            Effect::EditBundle { bundle, field } => {
                let prompt = act::bundle_asked(&self.state, bundle, field).unwrap();
                self.app.ask(prompt.expect("a field asked for in place"));
                return None;
            }
            Effect::ChooseField { items } => {
                let menu = act::fields(&self.state, &items).unwrap();
                self.app.ask(Prompt::Choose(menu));
                return None;
            }
            Effect::Edit { items, field } => {
                let prompt = act::asked(&self.state, &items, field).unwrap();
                self.app.ask(prompt.expect("a field asked for in place"));
                return None;
            }
            Effect::MoveBundle { bundle, to } => {
                act::move_bundle_event(&self.state, bundle, to).unwrap()
            }
            Effect::ArchiveBundle { bundle } => {
                act::archive_bundle_event(&self.state, bundle).unwrap()
            }
            Effect::SetBundlePriority { bundle, priority } => {
                act::bundle_priority_event(&self.state, bundle, priority).unwrap()
            }
            Effect::Change { items, change } => {
                let [item] = items[..] else {
                    panic!("one item: {items:?}");
                };
                act::change_event(&self.state, item, &change).unwrap()
            }
            other => panic!("not carried out here: {other:?}"),
        };
        self.fixture.apply(&mut self.state, 0, 2_000, event.clone());
        self.refresh();
        Some(event)
    }
}

#[test]
fn enter_on_a_bundle_opens_it_as_wf_bundle_show_prints_it() {
    let mut planned = Planned::new();
    assert_eq!(
        planned.app.item_rows(),
        vec![ItemRow::Bundle(planned.bundle), ItemRow::Task(planned.task)]
    );
    press(&mut planned.app, KeyCode::Enter);
    assert_eq!(
        planned.app.wanted().detail,
        Some(Detail::Bundle(planned.bundle))
    );
    planned.refresh();
    let Some(InView::Bundle { id, text }) = &planned.app.snapshot.in_view else {
        panic!("not a bundle: {:?}", planned.app.snapshot.in_view);
    };
    assert_eq!(*id, planned.bundle);
    let text = text.as_str();
    assert!(text.contains("Several principals"), "{text}");
    assert!(text.contains("Member invites"), "{text}");
    let shown = screen(&mut planned.app, 120, 20);
    assert!(shown.contains("Member invites"), "{shown}");
}

#[test]
fn m_on_a_bundle_moves_it_and_its_task_shows_as_held() {
    let mut planned = Planned::new();
    assert_eq!(planned.press(KeyCode::Char('m')), None);
    let shown = screen(&mut planned.app, 72, 20);
    assert!(shown.contains("move #"), "{shown}");
    // Its own state is not offered: draft comes first.
    let moved = planned.press(KeyCode::Enter);
    assert_eq!(
        moved,
        Some(EventBody::BundleMoved(BundleMoved {
            bundle: planned.bundle,
            to: BundleState::Draft,
            because: None,
        }))
    );
    let shown = screen(&mut planned.app, 72, 20);
    let task = shown
        .lines()
        .find(|line| line.contains("Member invites"))
        .unwrap();
    assert!(task.contains("held: bundle draft"), "{task}");
}

#[test]
fn p_and_the_edit_menu_on_a_bundle_set_its_priority() {
    let mut planned = Planned::new();
    planned.press(KeyCode::Char('p'));
    // It starts on the bundle's own.
    assert!(screen(&mut planned.app, 72, 20).contains("▐P2▌"));
    planned.press(KeyCode::Char('k'));
    assert_eq!(
        planned.press(KeyCode::Enter),
        Some(EventBody::BundleEdited(BundleEdited {
            bundle: planned.bundle,
            changes: vec![BundleChange::Priority(Some(Priority::P1))],
        }))
    );
    planned.press(KeyCode::Char('E'));
    let shown = screen(&mut planned.app, 72, 20);
    assert!(shown.contains("edit #"), "{shown}");
    let priority = shown
        .lines()
        .find(|line| line.contains("3  priority"))
        .unwrap();
    assert!(priority.contains("P1"), "{priority}");
    // The first is the editor, as `e` is.
    assert_eq!(
        press(&mut planned.app, KeyCode::Char('1')),
        Some(Effect::EditBundle {
            bundle: planned.bundle,
            field: BundleField::Text,
        })
    );
    planned.press(KeyCode::Char('E'));
    planned.press(KeyCode::Char('3'));
    planned.press(KeyCode::Char('j'));
    assert_eq!(
        planned.press(KeyCode::Enter),
        Some(EventBody::BundleEdited(BundleEdited {
            bundle: planned.bundle,
            changes: vec![BundleChange::Priority(Some(Priority::P2))],
        }))
    );
}

#[test]
fn a_on_a_done_bundle_archives_it_and_the_list_leaves_it_out() {
    let mut planned = Planned::new();
    assert!(
        act::archive_bundle_event(&planned.state, planned.bundle)
            .unwrap_err()
            .contains("only a done or cancelled bundle is archived")
    );
    let done = EventBody::BundleMoved(BundleMoved {
        bundle: planned.bundle,
        to: BundleState::Done,
        because: None,
    });
    planned.fixture.apply(&mut planned.state, 0, 1_500, done);
    planned.refresh();
    assert_eq!(
        planned.press(KeyCode::Char('A')),
        Some(EventBody::ItemArchived(ItemRef {
            item: planned.bundle.into()
        }))
    );
    // Its task is not archived with it, so the bundle still lists above it, as archived.
    assert_eq!(
        planned.app.item_rows(),
        vec![ItemRow::Bundle(planned.bundle), ItemRow::Task(planned.task)]
    );
    let shown = screen(&mut planned.app, 72, 20);
    let row = shown
        .lines()
        .find(|line| line.contains("Several principals"))
        .unwrap();
    assert!(row.contains("archived"), "{row}");
}

#[test]
fn c_on_a_bundle_comments_on_the_bundle() {
    let mut planned = Planned::new();
    press(&mut planned.app, KeyCode::Char('c'));
    type_text(&mut planned.app, "Plan the invites first");
    assert_eq!(
        press(&mut planned.app, KeyCode::Enter),
        Some(Effect::Comment {
            item: planned.bundle.into(),
            text: "Plan the invites first".to_owned(),
        })
    );
}

#[test]
fn keys_that_belong_to_tasks_do_nothing_on_a_bundle() {
    let mut planned = Planned::new();
    for key in ['s', 'w', 'D', 'x'] {
        assert_eq!(press(&mut planned.app, KeyCode::Char(key)), None, "{key}");
        assert!(planned.app.prompt.is_none(), "{key}");
    }
}

#[test]
fn n_on_a_bundle_or_one_of_its_tasks_writes_a_new_task_in_the_bundle() {
    let mut planned = Planned::new();
    let in_bundle = Some(Effect::AddTask {
        bundle: Some(planned.bundle),
    });
    assert_eq!(press(&mut planned.app, KeyCode::Char('n')), in_bundle);
    press(&mut planned.app, KeyCode::Char('j'));
    assert_eq!(press(&mut planned.app, KeyCode::Char('n')), in_bundle);
    let draft = act::new_task(Some(planned.bundle)).to_markdown().unwrap();
    assert!(
        draft.contains(&format!("bundle = \"{}\"", planned.bundle.short())),
        "{draft}"
    );
    // Grouped otherwise, a new task is in no bundle.
    press(&mut planned.app, KeyCode::Char('o'));
    planned.refresh();
    assert_eq!(
        press(&mut planned.app, KeyCode::Char('n')),
        Some(Effect::AddTask { bundle: None })
    );
}

#[test]
fn the_edit_menu_of_a_task_takes_it_out_of_its_bundle_and_puts_it_back() {
    let mut planned = Planned::new();
    press(&mut planned.app, KeyCode::Char('j'));
    planned.press(KeyCode::Char('E'));
    let shown = screen(&mut planned.app, 72, 24);
    let line = shown
        .lines()
        .find(|line| line.contains("8  bundle"))
        .unwrap();
    assert!(
        line.contains(&format!("#{} Several principals", planned.bundle.short())),
        "{line}"
    );
    planned.press(KeyCode::Char('8'));
    // The live bundles, then none; it starts on the task's.
    let shown = screen(&mut planned.app, 72, 24);
    assert!(shown.contains("bundle of #"), "{shown}");
    assert!(shown.contains("Several principals▌"), "{shown}");
    planned.press(KeyCode::Char('j'));
    assert_eq!(
        planned.press(KeyCode::Enter),
        Some(edit(planned.task, Change::Bundle(None)))
    );
    // Out of its bundle, it is listed after the bundles; the cursor stays on it.
    assert_eq!(
        planned.app.item_rows(),
        vec![ItemRow::Bundle(planned.bundle), ItemRow::Task(planned.task)]
    );
    assert!(screen(&mut planned.app, 72, 24).contains("no_bundle (1)"));
    planned.press(KeyCode::Char('E'));
    planned.press(KeyCode::Char('8'));
    planned.press(KeyCode::Char('k'));
    planned.press(KeyCode::Enter);
    assert_eq!(
        planned.state.task(planned.task).map(|task| match task {
            wf_core::item::TaskEntry::Live(live) => live.bundle(),
            wf_core::item::TaskEntry::Archived(_) => None,
        }),
        Some(Some(planned.bundle))
    );
}

#[test]
fn a_mention_on_a_bundle_shows_in_the_inbox_names_the_bundle_and_opens_it() {
    let mut planned = Planned::new();
    let daemon = Actor::Daemon(planned.fixture.founder.key());
    let mention = planned.fixture.author_as(
        &planned.state,
        0,
        daemon,
        2_000,
        comment(planned.bundle, "@ada the plan needs a decision"),
    );
    let comment = CommentId::from(mention.id());
    planned.state.receive(mention, Trust::Untrusted).unwrap();
    planned.refresh();
    press(&mut planned.app, KeyCode::Char('1'));
    let shown = screen(&mut planned.app, 72, 20);
    assert!(
        shown.contains(&format!("@ bundle #{}", planned.bundle.short())),
        "{shown}"
    );

    assert_eq!(
        planned.app.now_rows(),
        vec![NowRow::Mention(comment)],
        "the mention is all that waits"
    );
    press(&mut planned.app, KeyCode::Char('g'));
    assert_eq!(
        press(&mut planned.app, KeyCode::Char('M')),
        Some(Effect::MarkRead {
            item: planned.bundle.into(),
            unread: Unread::Mentions { up_to: comment },
        })
    );
    press(&mut planned.app, KeyCode::Enter);
    assert_eq!(
        planned.app.wanted().detail,
        Some(Detail::Bundle(planned.bundle))
    );
}

#[test]
fn a_draft_bundle_of_an_agent_waits_on_the_now_tab_opens_and_is_marked_read() {
    let mut planned = Planned::new();
    let founder = planned.fixture.founder.key();
    let mut apply = |body| planned.fixture.apply(&mut planned.state, 0, 2_000, body);
    apply(define_agent("coder"));
    let session = SessionId::from(apply(start_session("coder", planned.task)).id());
    let agent = planned.fixture.agent_actor("coder", session);
    let drafted = planned.fixture.author_as(
        &planned.state,
        0,
        agent,
        2_001,
        create_bundle("Offline mode", BundleState::Draft),
    );
    let bundle = BundleId::from(drafted.id());
    planned.state.receive(drafted, Trust::Untrusted).unwrap();
    planned.refresh();
    press(&mut planned.app, KeyCode::Char('1'));
    press(&mut planned.app, KeyCode::Char('g'));

    let shown = screen(&mut planned.app, 72, 20);
    let row = format!("• bundle #{} Offline mode", bundle.short());
    assert!(shown.contains(&row), "{shown}");
    assert!(shown.contains("draft: drafted by @"), "{shown}");
    assert_eq!(
        press(&mut planned.app, KeyCode::Char('M')),
        Some(Effect::MarkRead {
            item: bundle.into(),
            unread: Unread::Draft,
        })
    );
    press(&mut planned.app, KeyCode::Enter);
    assert_eq!(planned.app.wanted().detail, Some(Detail::Bundle(bundle)));

    let read = Unread::Draft.marks(bundle.into()).remove(0);
    planned.fixture.apply(&mut planned.state, 0, 2_002, read);
    assert!(planned.state.inbox(founder).is_empty());
    planned.refresh();
    let shown = screen(&mut planned.app, 72, 20);
    assert!(!shown.contains(&row), "{shown}");
}

/// The tasks of [`with_bundles`] by state, with a longer title and with finished tasks: one in
/// `Several principals`, and the one task of `Shipped`, done.
fn with_bundles_by_state() -> Snapshot {
    let mut snapshot = with_bundles();
    let mut open = snapshot.items.remove(0).tasks;
    open[0].title = "Dashboard: the Log tab scrolls through the whole event stream".to_owned();
    open[0].steps = Some(StepsView { done: 0, total: 5 });
    open[1].steps = Some(StepsView { done: 1, total: 4 });
    open[1].priority = Some(Priority::P2);
    open[2].readiness = Some(Readiness::Blocked);
    let shipped = bundle(
        43,
        "Shipped with the first release",
        BundleState::Done,
        None,
        &[(ShownState::Done, 1)],
    );
    let done = vec![
        in_bundle(
            item_row(8, "Invite flow", ShownState::Done),
            &snapshot.bundles[0],
        ),
        in_bundle(item_row(9, "Install script", ShownState::Done), &shipped),
    ];
    let group = |group: &str, items| TaskGroup {
        group: group.to_owned(),
        tasks: items,
    };
    snapshot.items = vec![group("open", open), group("done", done)];
    snapshot.bundles.push(shipped);
    snapshot
}

/// The dashboard on the Tasks tab, grouped by state, in a window `width` wide.
fn by_state_app(width: u16) -> App {
    let mut app = app();
    app.resize(width, 20);
    press(&mut app, KeyCode::Char('2'));
    app.refresh(with_bundles_by_state());
    app
}

/// The line of the screen with `text`.
#[track_caller]
fn line_with(app: &mut App, width: u16, text: &str) -> String {
    let shown = Drawn::of(app, width, 20);
    let (_, row) = shown.find(text);
    shown.lines()[usize::from(row)].clone()
}

/// Whether bundles show on the screen, and how: by the title and the id of `Plan for later`.
fn shown_bundles(app: &mut App, width: u16) -> (bool, bool) {
    let line = line_with(app, width, "Write the plan");
    (line.contains("Plan for later"), line.contains("#feussk"))
}

const HIDDEN: (bool, bool) = (false, false);
const TITLES: (bool, bool) = (true, false);
const IDS: (bool, bool) = (false, true);

#[test]
fn b_shows_the_bundles_by_title_then_by_id_and_hides_them_again() {
    let mut app = by_state_app(100);
    insta::assert_snapshot!("bundles_hidden", screen(&mut app, 100, 20));
    press(&mut app, KeyCode::Char('B'));
    insta::assert_snapshot!("bundles_by_title", screen(&mut app, 100, 20));
    let drawn = Drawn::of(&mut app, 100, 20);
    let (column, row) = drawn.find("Plan for later");
    assert_eq!(
        drawn.style_at(column, row).add_modifier,
        Style::from(theme::text_dimmed()).add_modifier
    );
    press(&mut app, KeyCode::Char('B'));
    insta::assert_snapshot!("bundles_by_id", screen(&mut app, 100, 20));
    press(&mut app, KeyCode::Char('B'));
    assert_eq!(shown_bundles(&mut app, 100), HIDDEN);
}

#[test]
fn b_goes_between_hidden_and_ids_in_a_list_too_narrow_for_titles() {
    for width in [60, 89] {
        let mut app = by_state_app(width);
        for expected in [HIDDEN, IDS, HIDDEN, IDS] {
            assert_eq!(shown_bundles(&mut app, width), expected, "{width}");
            press(&mut app, KeyCode::Char('B'));
        }
    }
}

#[test]
fn titles_show_as_ids_while_the_list_is_too_narrow_and_hidden_stays_hidden() {
    let mut app = by_state_app(90);
    app.resize(89, 20);
    assert_eq!(shown_bundles(&mut app, 89), HIDDEN);
    app.resize(90, 20);
    press(&mut app, KeyCode::Char('B'));
    assert_eq!(shown_bundles(&mut app, 90), TITLES);
    app.resize(89, 20);
    assert_eq!(shown_bundles(&mut app, 89), IDS);
    app.resize(90, 20);
    assert_eq!(shown_bundles(&mut app, 90), TITLES);
}

#[test]
fn a_list_beside_a_detail_has_bundles_by_its_own_width_not_that_of_the_window() {
    let mut app = by_state_app(160);
    press(&mut app, KeyCode::Char('B'));
    assert_eq!(shown_bundles(&mut app, 160), IDS);
    // `H` folds the detail away.
    press(&mut app, KeyCode::Char('H'));
    assert_eq!(shown_bundles(&mut app, 160), TITLES);
}

#[test]
fn a_task_without_a_bundle_keeps_no_room_for_one_nor_moves_those_of_the_others() {
    let mut app = by_state_app(100);
    press(&mut app, KeyCode::Char('B'));
    let start = |app: &mut App| Drawn::of(app, 100, 20).find("Plan for later").0;
    let before = start(&mut app);
    let mut snapshot = with_bundles_by_state();
    let loose = &mut snapshot.items[0].tasks[3];
    loose.title = "A task without a bundle, whose long title goes on up to its own text".to_owned();
    // Wider at the right end than any task in a bundle.
    loose.readiness = Some(Readiness::Held(HeldBy::Workforce));
    let title = loose.title.clone();
    app.refresh(snapshot);
    let line = line_with(&mut app, 100, "A task without");
    assert!(line.contains(&title), "{line}");
    assert_eq!(start(&mut app), before);
}

#[test]
fn b_does_nothing_while_the_rows_are_grouped_by_bundle() {
    let mut app = by_state_app(100);
    press(&mut app, KeyCode::Char('o'));
    app.refresh(with_bundles_by_state());
    let before = screen(&mut app, 100, 20);
    press(&mut app, KeyCode::Char('B'));
    assert_eq!(screen(&mut app, 100, 20), before);
    // Nor does it show once they are grouped otherwise.
    while task_listing(&app).map(|listing| listing.grouping) != Some(TaskGrouping::State) {
        press(&mut app, KeyCode::Char('o'));
    }
    app.refresh(with_bundles_by_state());
    assert_eq!(shown_bundles(&mut app, 100), HIDDEN);
}

#[test]
fn the_id_of_a_task_in_a_bundle_has_its_own_colour_but_not_grouped_by_bundle() {
    let mut app = by_state_app(100);
    let colour = |app: &mut App, id: &str| {
        let drawn = Drawn::of(app, 100, 20);
        let (column, row) = drawn.find(id);
        drawn.style_at(column, row).fg
    };
    let bundled = Style::from(theme::id_bundled()).fg;
    let plain = Style::from(theme::id()).fg;
    assert_ne!(bundled, plain);
    assert_eq!(colour(&mut app, "#aydamb"), bundled);
    assert_eq!(colour(&mut app, "#a4dqob"), plain);
    press(&mut app, KeyCode::Char('o'));
    app.refresh(with_bundles_by_state());
    assert_eq!(colour(&mut app, "#aydamb"), plain);
}

#[test]
fn the_bottom_line_leaves_the_keys_for_finished_tasks_and_bundles_to_the_popup() {
    let mut app = by_state_app(100);
    let shown = screen(&mut app, 100, 20);
    let bottom = shown.lines().last().unwrap_or_default();
    assert!(bottom.contains("? keys"), "{bottom}");
    assert!(!bottom.contains("finished"), "{bottom}");
    assert!(!bottom.contains("bundle"), "{bottom}");
}

#[test]
fn a_dot_hides_the_finished_tasks_and_shows_them_again() {
    let mut app = by_state_app(100);
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("Invite flow"), "{shown}");
    press(&mut app, KeyCode::Char('.'));
    let shown = screen(&mut app, 100, 20);
    for hidden in ["done (", "Invite flow", "Install script"] {
        assert!(!shown.contains(hidden), "{shown}");
    }
    assert!(shown.contains("Loose task"), "{shown}");
    assert!(
        shown.contains("by state · sorted by priority · finished hidden"),
        "{shown}"
    );
    press(&mut app, KeyCode::Char('.'));
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains("Invite flow"), "{shown}");
    assert!(!shown.contains("finished hidden"), "{shown}");
}

#[test]
fn the_heading_wraps_rather_than_cut_off_that_finished_tasks_are_hidden() {
    let mut app = by_state_app(60);
    press(&mut app, KeyCode::Char('F'));
    press(&mut app, KeyCode::Char('.'));
    press(&mut app, KeyCode::Char(' '));
    let shown = screen(&mut app, 60, 20);
    assert!(shown.contains("only ready"), "{shown}");
    assert!(shown.contains("finished hidden · 1 marked"), "{shown}");
}

#[test]
fn hiding_finished_tasks_hides_finished_bundles_and_keeps_the_open_ones_with_their_progress() {
    let mut app = by_state_app(100);
    press(&mut app, KeyCode::Char('o'));
    let mut snapshot = with_bundles_by_state();
    // An open bundle with nothing but finished tasks, and a done one with a task left.
    let mut finished = bundle(44, "All done", BundleState::Open, None, &[]);
    finished.progress.tasks = [(ShownState::Done, 1)].into();
    let left_over = bundle(45, "Left over", BundleState::Cancelled, None, &[]);
    snapshot.items[1].tasks.push(in_bundle(
        item_row(10, "Sign the build", ShownState::Cancelled),
        &finished,
    ));
    snapshot.items[0].tasks.push(in_bundle(
        item_row(11, "Not dropped yet", ShownState::Open),
        &left_over,
    ));
    snapshot.bundles.extend([finished, left_over]);
    app.refresh(snapshot);
    let before = app.item_rows();
    assert!(before.contains(&ItemRow::Bundle(bundle_id(43))));
    press(&mut app, KeyCode::Char('.'));
    assert_eq!(
        app.item_rows(),
        vec![
            ItemRow::Bundle(bundle_id(40)),
            ItemRow::Task(task_id(4)),
            ItemRow::Task(task_id(5)),
            ItemRow::Bundle(bundle_id(41)),
            ItemRow::Task(task_id(6)),
            ItemRow::Bundle(bundle_id(42)),
            ItemRow::Bundle(bundle_id(44)),
            ItemRow::Bundle(bundle_id(45)),
            ItemRow::Task(task_id(11)),
            ItemRow::Task(task_id(7)),
        ]
    );
    assert!(line_with(&mut app, 100, "All done").contains("open 1/1"));
    assert!(line_with(&mut app, 100, "Several principals").contains("open 1/3"));
}

#[test]
fn hiding_finished_tasks_unmarks_them() {
    let mut app = by_state_app(100);
    // Every task, from the first to the last.
    for _ in 0..5 {
        press(&mut app, KeyCode::Char('J'));
    }
    assert_eq!(app.marked_tasks().len(), 6);
    press(&mut app, KeyCode::Char('.'));
    let unfinished = [4, 5, 6, 7].map(task_id);
    assert_eq!(app.marked_tasks(), unfinished);
    press(&mut app, KeyCode::Char('.'));
    assert_eq!(app.marked_tasks(), unfinished);
}

#[test]
fn a_list_of_only_finished_tasks_says_that_none_is_unfinished_while_they_are_hidden() {
    let mut app = by_state_app(100);
    let mut snapshot = with_bundles_by_state();
    snapshot.items.remove(0);
    app.refresh(snapshot);
    press(&mut app, KeyCode::Char('.'));
    let shown = screen(&mut app, 100, 20);
    assert!(shown.contains(" no unfinished tasks"), "{shown}");
}
