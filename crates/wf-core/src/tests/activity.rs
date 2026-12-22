use crate::activity::Activity;
use crate::activity_index::ActivityIndex;
use crate::event::{Event, EventBody, TaskMoved};
use crate::id::{CommentId, HashId, SessionId, TaskId};
use crate::item::TaskState;
use crate::session::EndReason;
use crate::state::State;
use crate::testing::*;

struct Log {
    fixture: Fixture,
    state: State,
    events: Vec<Event>,
    clock: u64,
}

impl Log {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let state = fixture.state();
        let mut log = Self {
            fixture,
            state,
            events: Vec::new(),
            clock: 2_000,
        };
        log.apply(define_agent("coder"));
        log
    }

    fn apply(&mut self, body: EventBody) -> Event {
        self.clock += 1;
        let event = self.fixture.apply(&mut self.state, 0, self.clock, body);
        self.events.push(event.clone());
        event
    }

    /// The activity of `item`; it must not depend on the events a reader may leave out.
    fn activity(&self, item: TaskId) -> Vec<Activity> {
        let candidates: Vec<Event> = self
            .events
            .iter()
            .filter(|event| self.state.can_be_activity_of(item.into(), event))
            .cloned()
            .collect();
        let mut index = ActivityIndex::default();
        for event in &self.events {
            index.push(&self.state, event);
        }
        let indexed: Vec<Event> = index
            .candidates(&self.state, &[item.into()])
            .into_iter()
            .map(|position| self.events[position as usize].clone())
            .filter(|event| self.state.can_be_activity_of(item.into(), event))
            .collect();
        assert_eq!(indexed, candidates, "the index leaves out an event");
        let activity = |events: &[Event]| -> Vec<Activity> {
            self.state
                .activity(item.into(), events)
                .into_iter()
                .map(|entry| entry.activity)
                .collect()
        };
        assert_eq!(activity(&candidates), activity(&self.events));
        activity(&self.events)
    }
}

fn moved_for(item: TaskId, to: TaskState, session: SessionId) -> EventBody {
    EventBody::TaskMoved(TaskMoved {
        task: item,
        to,
        by_session: Some(session),
        because: None,
    })
}

#[test]
fn a_session_shows_the_moves_it_caused_at_its_start_and_end() {
    let mut log = Log::new();
    let task: TaskId = log.apply(create("work")).id().into();
    let session: SessionId = log.apply(start_session("coder", task)).id().into();
    log.apply(moved_for(task, TaskState::Active, session));
    log.apply(moved_for(task, TaskState::Done, session));
    log.apply(end_session(session, EndReason::Submitted));
    log.apply(moved(task, TaskState::Open));

    assert_eq!(
        log.activity(task),
        [
            Activity::Created,
            Activity::SessionStarted {
                session,
                role: crate::session::SessionRole::Work
            },
            Activity::SessionEnded {
                session,
                reason: EndReason::Submitted,
                moved_to: Some(TaskState::Done),
                because: None,
                head: None,
            },
            Activity::Moved {
                to: TaskState::Open,
                because: None
            },
        ]
    );
}

#[test]
fn what_other_items_do_shows_where_it_changes_this_one() {
    let mut log = Log::new();
    let task: TaskId = log.apply(create("work")).id().into();
    let first: TaskId = log.apply(create("first")).id().into();
    let later: TaskId = log.apply(create("later")).id().into();
    log.apply(depends_on(task, first));
    log.apply(depends_on(later, task));
    log.apply(comment(later, &format!("after #{}", task.short())));
    log.apply(moved(first, TaskState::Active));
    log.apply(moved(first, TaskState::Done));

    let activity = log.activity(task);
    assert_eq!(
        activity[1..],
        [
            Activity::DependsOn(crate::crdt::SetChange::Add(first)),
            Activity::Dependent(crate::crdt::SetChange::Add(later)),
            Activity::ReferencedIn {
                item: later.into(),
                comment: None
            },
            Activity::DependencyFinished {
                item: first,
                to: TaskState::Done,
            },
        ]
    );
}

#[test]
fn a_task_created_with_a_dependency_shows_on_the_task_it_waits_for() {
    let mut log = Log::new();
    let task: TaskId = log.apply(create("work")).id().into();
    let later: TaskId = log.apply(create_placed("later", None, &[task])).id().into();
    assert_eq!(
        log.activity(task)[1..],
        [Activity::Dependent(crate::crdt::SetChange::Add(later))]
    );
    assert_eq!(log.activity(later), [Activity::Created]);
}

#[test]
fn a_reference_to_a_comment_names_the_comment() {
    let mut log = Log::new();
    let task: TaskId = log.apply(create("work")).id().into();
    let said: CommentId = log.apply(comment(task, "use humantime")).id().into();
    let other: TaskId = log.apply(create("other")).id().into();
    log.apply(comment(
        other,
        &format!("see #{t}/{c} and #{t}", t = task.short(), c = said.short()),
    ));

    let activity = log.activity(task);
    assert_eq!(
        activity[2..],
        [
            Activity::ReferencedIn {
                item: other.into(),
                comment: None
            },
            Activity::ReferencedIn {
                item: other.into(),
                comment: Some(said)
            },
        ]
    );
}

#[test]
fn a_body_edit_that_lost_to_a_concurrent_one_is_kept() {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    let created = fixture.apply(&mut state, 0, 2_000, create("work"));
    let task: TaskId = created.id().into();
    let body = |text: &str| edit(task, crate::event::Change::Body(text.into()));
    let first = fixture.author(&state, 0, 3_000, body("- [ ] mine"));
    let second = fixture.author(&state, 1, 3_001, body("- [ ] theirs"));
    for event in [&first, &second] {
        state
            .receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
    }
    let events = [created, first, second];
    let activity: Vec<Activity> = state
        .activity(task.into(), &events)
        .into_iter()
        .map(|entry| entry.activity)
        .collect();
    assert_eq!(
        activity[1..],
        [
            Activity::BodyOverwritten {
                body: "- [ ] mine".into()
            },
            Activity::Edited(crate::event::Change::Body("- [ ] theirs".into())),
        ]
    );
}

#[test]
fn the_items_created_around_one_are_not_its_creation_but_may_refer_to_it() {
    let mut log = Log::new();
    let before: TaskId = log.apply(create("before")).id().into();
    let task: TaskId = log.apply(create("work")).id().into();
    let mentioning = format!("after #{}", task.short());
    let after: TaskId = log
        .apply(create_with_body("after", &mentioning))
        .id()
        .into();
    log.apply(comment(before, &format!("not #{}", after.short())));
    log.apply(comment(before, &mentioning));
    log.apply(edit(task, crate::event::Change::Body("- [ ] one".into())));

    assert_eq!(
        log.activity(task),
        [
            Activity::Created,
            Activity::ReferencedIn {
                item: after.into(),
                comment: None
            },
            Activity::ReferencedIn {
                item: before.into(),
                comment: None
            },
            Activity::Edited(crate::event::Change::Body("- [ ] one".into())),
        ]
    );
}

#[test]
fn an_archived_item_still_shows_its_creation() {
    let mut log = Log::new();
    log.apply(create("other"));
    let task: TaskId = log.apply(create("work")).id().into();
    log.apply(archive(task));

    assert_eq!(log.activity(task)[0], Activity::Created);
}

#[test]
fn archiving_a_task_only_adds_that_to_its_activity() {
    let mut log = Log::new();
    let dependency: TaskId = log.apply(create("dependency")).id().into();
    let task: TaskId = log.apply(create("work")).id().into();
    log.apply(depends_on(task, dependency));
    log.apply(moved(dependency, TaskState::Done));
    log.apply(moved(task, TaskState::Done));
    let mut expected = log.activity(task);
    log.apply(archive(task));

    expected.push(Activity::Archived);
    assert_eq!(log.activity(task), expected);
}
