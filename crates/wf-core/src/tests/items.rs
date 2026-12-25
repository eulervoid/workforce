use crate::crdt::SetChange;
use crate::event::Change;
use crate::graph::{Blocked, Readiness, UnfinishedDependency};
use crate::id::{HashId, TaskId};
use crate::item::{TaskEntry, TaskState, WrittenIn};
use crate::name::Label;
use crate::refs::Mention;
use crate::resolve::{Backlink, MentionTarget, Reference, Source};
use crate::shown::ShownState;
use crate::state::State;
use crate::testing::*;

fn item_id(event: &crate::event::Event) -> TaskId {
    event.id().into()
}

fn state_of(state: &State, item: TaskId) -> TaskState {
    state.task(item).unwrap().state()
}

fn ready_ids(state: &State) -> Vec<TaskId> {
    state.ready_tasks().iter().map(|item| item.id()).collect()
}

#[test]
fn new_items_start_open() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("Sync feeds")));
    assert_eq!(state_of(&state, task), TaskState::Open);
}

#[test]
fn a_draft_is_never_ready_until_it_is_opened() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let draft = create_in("think first", TaskState::Draft);
    assert_eq!(state.check_policy(&draft), Ok(()));
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, draft));
    assert_eq!(state_of(&state, task), TaskState::Draft);
    assert!(ready_ids(&state).is_empty());
    fixture.apply(&mut state, 0, 2_001, moved(task, TaskState::Open));
    assert_eq!(ready_ids(&state), vec![task]);
}

#[test]
fn items_are_created_open_or_as_drafts() {
    use crate::validate::PolicyViolation;
    let fixture = Fixture::new(1);
    let state = fixture.state();
    for refused in [
        TaskState::Active,
        TaskState::Review,
        TaskState::Done,
        TaskState::Cancelled,
    ] {
        assert_eq!(
            state.check_policy(&create_in("a", refused)),
            Err(PolicyViolation::CreatedInState(refused))
        );
    }
    for allowed in [TaskState::Open, TaskState::Draft] {
        assert_eq!(state.check_policy(&create_in("a", allowed)), Ok(()));
    }
}

#[test]
fn a_task_waits_for_the_task_it_depends_on() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("Implement feed sync")));
    let first = item_id(&fixture.apply(&mut state, 0, 2_001, create("Pick a hash")));
    assert_eq!(ready_ids(&state).len(), 2);

    fixture.apply(&mut state, 0, 2_002, depends_on(task, first));
    assert_eq!(ready_ids(&state), vec![first]);
    let graph = state.dependency_graph();
    let unfinished = state.unfinished_dependencies(&graph, task);
    assert_eq!(unfinished.len(), 1);
    assert_eq!(unfinished[0].item, first);
    assert_eq!(unfinished[0].state, Some(ShownState::Open));
    assert_eq!(graph.dependents(first).collect::<Vec<_>>(), vec![task]);

    fixture.apply(&mut state, 0, 2_003, moved(first, TaskState::Done));
    assert_eq!(ready_ids(&state), vec![task]);
}

#[test]
fn no_work_starts_on_a_blocked_task() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("Implement feed sync")));
    let first = item_id(&fixture.apply(&mut state, 0, 2_001, create("Pick a hash")));
    fixture.apply(&mut state, 0, 2_002, depends_on(task, first));
    let refused = state.ensure_unblocked(task);
    assert_eq!(
        refused,
        Err(Blocked::Dependencies {
            task,
            unfinished: vec![UnfinishedDependency {
                item: first,
                state: Some(ShownState::Open),
            }],
        })
    );
    assert_eq!(
        refused.unwrap_err().to_string(),
        format!(
            "#{} is blocked: it depends on #{} (open), which is not done",
            task.short(),
            first.short()
        )
    );

    fixture.apply(&mut state, 0, 2_003, moved(first, TaskState::Done));
    assert_eq!(state.ensure_unblocked(task), Ok(()));

    let question = fixture.apply(&mut state, 0, 2_004, blocker(task, "which hash?"));
    assert_eq!(
        state.ensure_unblocked(task),
        Err(Blocked::OpenBlocker { task })
    );
    fixture.apply(
        &mut state,
        0,
        2_005,
        resolving(task, "blake3", &[question.id().into()]),
    );
    assert_eq!(state.ensure_unblocked(task), Ok(()));
}

#[test]
fn only_open_items_are_ready() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("work")));
    for (offset, target) in TaskState::ALL.into_iter().enumerate() {
        fixture.apply(&mut state, 0, 3_000 + offset as u64, moved(task, target));
        assert_eq!(state_of(&state, task), target);
        let ready = target == TaskState::Open;
        assert_eq!(ready_ids(&state).contains(&task), ready, "{target}");
    }
}

fn readiness(state: &State, item: TaskId) -> Option<Readiness> {
    let TaskEntry::Live(live) = state.task(item).unwrap() else {
        panic!("live")
    };
    state.readiness(&state.dependency_graph(), live)
}

#[test]
fn done_satisfies_dependents_but_cancelled_strands_them() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let part = item_id(&fixture.apply(&mut state, 0, 2_000, create("part")));
    let whole = item_id(&fixture.apply(&mut state, 0, 2_001, create("whole")));
    assert_eq!(readiness(&state, whole), Some(Readiness::Ready));
    fixture.apply(&mut state, 0, 2_002, depends_on(whole, part));
    assert_eq!(readiness(&state, whole), Some(Readiness::Blocked));

    fixture.apply(&mut state, 0, 2_003, moved(part, TaskState::Cancelled));
    let graph = state.dependency_graph();
    let unfinished = state.unfinished_dependencies(&graph, whole);
    assert_eq!(unfinished.len(), 1);
    assert_eq!(unfinished[0].state, Some(ShownState::Cancelled));
    assert!(!ready_ids(&state).contains(&whole));
    assert_eq!(readiness(&state, whole), Some(Readiness::Stranded));
    assert_eq!(readiness(&state, part), None);

    fixture.apply(&mut state, 0, 2_004, moved(part, TaskState::Done));
    assert!(ready_ids(&state).contains(&whole));
    assert_eq!(readiness(&state, whole), Some(Readiness::Ready));
}

#[test]
fn archiving_leaves_a_stub_and_keeps_dependencies_resolving() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let part = item_id(&fixture.apply(&mut state, 0, 2_000, create("part")));
    let whole = item_id(&fixture.apply(&mut state, 0, 2_001, create("whole")));
    fixture.apply(&mut state, 0, 2_002, depends_on(whole, part));
    fixture.apply(&mut state, 0, 2_003, moved(part, TaskState::Done));
    fixture.apply(&mut state, 0, 2_004, archive(part));

    let TaskEntry::Archived(stub) = state.task(part).unwrap() else {
        panic!("archived items are stubs")
    };
    assert_eq!(stub.title(), "part");
    assert_eq!(state.live_tasks().count(), 1);
    assert!(
        ready_ids(&state).contains(&whole),
        "done dependency still counts"
    );

    fixture.apply(&mut state, 0, 2_005, unarchive(part));
    assert!(matches!(state.task(part).unwrap(), TaskEntry::Live(_)));
}

#[test]
fn archive_rules_are_checked_by_the_author() {
    use crate::validate::PolicyViolation;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("work")));
    assert_eq!(
        state.check_policy(&archive(task)),
        Err(PolicyViolation::ArchiveRequiresTerminal {
            state: TaskState::Open
        })
    );
    assert_eq!(
        state.check_policy(&unarchive(task)),
        Err(PolicyViolation::NotArchived(task.into()))
    );
    fixture.apply(&mut state, 0, 2_001, moved(task, TaskState::Cancelled));
    assert_eq!(state.check_policy(&archive(task)), Ok(()));
    fixture.apply(&mut state, 0, 2_002, archive(task));
    assert_eq!(
        state.check_policy(&archive(task)),
        Err(PolicyViolation::AlreadyArchived(task.into()))
    );
}

#[test]
fn every_item_has_every_field_and_state() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let other = item_id(&fixture.apply(&mut state, 0, 2_001, create("b")));
    let label = SetChange::Add(Label::new("area:core").unwrap());
    for allowed in [
        edit(task, Change::Priority(Some(crate::item::Priority::P1))),
        edit(task, Change::Labels(label)),
        depends_on(task, other),
    ] {
        assert_eq!(state.check_policy(&allowed), Ok(()));
    }
    for to in TaskState::ALL {
        assert_eq!(state.check_policy(&moved(task, to)), Ok(()));
    }
}

#[test]
fn items_need_a_priority() {
    use crate::event::EventBody;
    use crate::validate::PolicyViolation;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let EventBody::TaskCreated(mut created) = create("b") else {
        unreachable!()
    };
    created.priority = None;
    assert!(matches!(
        state.check_policy(&EventBody::TaskCreated(created)),
        Err(PolicyViolation::PriorityRequired)
    ));
    assert!(matches!(
        state.check_policy(&edit(task, Change::Priority(None))),
        Err(PolicyViolation::PriorityRequired)
    ));
    assert_eq!(
        state.check_policy(&edit(
            task,
            Change::Priority(Some(crate::item::Priority::P0))
        )),
        Ok(())
    );
}

#[test]
fn a_local_dependency_cycle_is_refused() {
    use crate::validate::PolicyViolation;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let first = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let second = item_id(&fixture.apply(&mut state, 0, 2_001, create("b")));
    fixture.apply(&mut state, 0, 2_002, depends_on(first, second));
    assert_eq!(
        state.check_policy(&depends_on(second, first)),
        Err(PolicyViolation::DependencyCycle {
            from: second,
            to: first
        })
    );
}

#[test]
fn concurrent_links_forming_a_cycle_resolve_the_same_way_everywhere() {
    let fixture = Fixture::new(2);
    let mut left = fixture.state();
    let first = item_id(&fixture.apply(&mut left, 0, 2_000, create("a")));
    let second = item_id(&fixture.apply(&mut left, 0, 2_001, create("b")));
    let mut right = left.clone();

    let a_on_b = fixture.author(&left, 0, 3_000, depends_on(first, second));
    let b_on_a = fixture.author(&right, 1, 3_001, depends_on(second, first));
    for (state, events) in [
        (&mut left, [&a_on_b, &b_on_a]),
        (&mut right, [&b_on_a, &a_on_b]),
    ] {
        for event in events {
            state
                .receive((*event).clone(), crate::state::Trust::Untrusted)
                .unwrap();
        }
    }
    assert_eq!(left, right);
    let graph = left.dependency_graph();
    assert_eq!(graph.ignored().len(), 1);
    // The edge with the greatest (hlc, id) is the one that is ignored.
    assert!(graph.is_ignored(second, first));
    assert!(!graph.is_ignored(first, second));
    assert!(!graph.reaches(second, first));
}

#[test]
fn concurrent_label_add_beats_remove() {
    let fixture = Fixture::new(2);
    let mut left = fixture.state();
    let task = item_id(&fixture.apply(&mut left, 0, 2_000, create("a")));
    let label = Label::new("urgent").unwrap();
    fixture.apply(
        &mut left,
        0,
        2_001,
        edit(task, Change::Labels(SetChange::Add(label.clone()))),
    );
    let mut right = left.clone();

    let removal = {
        let TaskEntry::Live(item) = left.task(task).unwrap() else {
            panic!()
        };
        item.labels().removal(&label)
    };
    let remove = fixture.author(&left, 0, 3_000, edit(task, Change::Labels(removal)));
    let add_again = fixture.author(
        &right,
        1,
        3_001,
        edit(task, Change::Labels(SetChange::Add(label.clone()))),
    );
    for event in [&remove, &add_again] {
        left.receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
    }
    for event in [&add_again, &remove] {
        right
            .receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
    }
    assert_eq!(left, right);
    let TaskEntry::Live(item) = left.task(task).unwrap() else {
        panic!()
    };
    assert!(item.labels().contains(&label));
}

#[test]
fn concurrent_edits_resolve_by_hlc_then_event_id() {
    let fixture = Fixture::new(2);
    let mut left = fixture.state();
    let task = item_id(&fixture.apply(&mut left, 0, 2_000, create("a")));
    let mut right = left.clone();
    let first = fixture.author(&left, 0, 3_000, edit(task, Change::Title("first".into())));
    let second = fixture.author(&right, 1, 3_500, edit(task, Change::Title("second".into())));
    for event in [&first, &second] {
        left.receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
    }
    for event in [&second, &first] {
        right
            .receive(event.clone(), crate::state::Trust::Untrusted)
            .unwrap();
    }
    assert_eq!(left, right);
    assert_eq!(left.task(task).unwrap().title(), "second");
}

#[test]
fn references_mentions_and_backlinks_resolve_against_the_state() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    fixture.apply(&mut state, 0, 1_500, define_agent("coder"));
    let question = item_id(&fixture.apply(&mut state, 0, 2_000, create("Pick a hash")));
    let task = item_id(&fixture.apply(
        &mut state,
        0,
        2_001,
        create_with_body(
            "Sync",
            &format!(
                "blocked on #{} and `#{}` or #zzzz",
                question.short(),
                question.short()
            ),
        ),
    ));
    let note = fixture.apply(
        &mut state,
        0,
        2_002,
        comment(
            task,
            &format!(
                "see #{}, @coder please keep it small, cc @ada @nobody",
                question.short()
            ),
        ),
    );

    let TaskEntry::Live(task_item) = state.task(task).unwrap() else {
        panic!()
    };
    assert_eq!(
        state.references_from(task_item.item()),
        [Reference::Item(question.into())].into()
    );

    let backlinks = state.backlinks(question.into());
    assert_eq!(
        backlinks,
        vec![
            Backlink {
                from: Source {
                    item: task.into(),
                    written_in: WrittenIn::Body
                },
                comment: None
            },
            Backlink {
                from: Source {
                    item: task.into(),
                    written_in: WrittenIn::Comment(note.id().into())
                },
                comment: None
            },
        ]
    );

    let mentioned = state.mentions_in(task_item.item());
    let ada = fixture.founder.key();
    assert!(mentioned.contains(&MentionTarget::Principal(ada)));
    assert!(mentioned.iter().any(
        |target| matches!(target, MentionTarget::Agent(agent) if agent.name.as_str() == "coder")
    ));
    assert_eq!(mentioned.len(), 2, "@nobody does not resolve");

    let sources = state.mentions_of(&MentionTarget::Principal(ada));
    assert_eq!(
        sources,
        vec![Source {
            item: task.into(),
            written_in: WrittenIn::Comment(note.id().into())
        }]
    );

    let resolver = state.resolver();
    assert_eq!(
        resolver.mention(&Mention::Agent {
            principal: "ada".into(),
            agent: "coder".into()
        }),
        resolver.mention(&Mention::Short("coder".into()))
    );
    assert_eq!(resolver.mention(&Mention::Short("ghost".into())), None);
}

#[test]
fn item_prefixes_resolve_like_git() {
    use crate::id::PrefixError;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let resolver = state.resolver();
    assert_eq!(resolver.item(&task.to_base32()[..6]), Ok(task.into()));
    assert_eq!(resolver.item(&task.to_base32()), Ok(task.into()));
    assert!(matches!(resolver.item("ab"), Err(PrefixError::TooShort(_))));
    assert!(matches!(
        resolver.item("2222222"),
        Err(PrefixError::NotFound(_))
    ));
}

#[test]
fn comment_references_resolve_among_the_comments_of_their_item() {
    use crate::id::{CommentId, PrefixError};
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    let said: CommentId = fixture
        .apply(&mut state, 0, 2_001, comment(task, "use humantime"))
        .id()
        .into();
    let other = item_id(&fixture.apply(
        &mut state,
        0,
        2_002,
        create_with_body(
            "b",
            &format!(
                "as #{}/{} says, and #{}/zzzz",
                task.short(),
                said.short(),
                task.short()
            ),
        ),
    ));

    let resolver = state.resolver();
    assert_eq!(
        resolver.comment(&task.short(), &said.short()),
        Ok((task.into(), said))
    );
    assert!(matches!(
        resolver.comment(&task.short(), "zzzz"),
        Err(PrefixError::NotFound(_))
    ));
    assert!(matches!(
        resolver.comment(&other.short(), &said.short()),
        Err(PrefixError::NotFound(_))
    ));

    let TaskEntry::Live(other_item) = state.task(other).unwrap() else {
        panic!()
    };
    assert_eq!(
        state.references_from(other_item.item()),
        [Reference::Comment {
            item: task.into(),
            comment: said
        }]
        .into(),
        "a comment that does not resolve is plain text"
    );
    assert_eq!(
        state.backlinks(task.into()),
        vec![Backlink {
            from: Source {
                item: other.into(),
                written_in: WrittenIn::Body
            },
            comment: Some(said)
        }]
    );
}

fn done_steps(state: &State, item: TaskId) -> Vec<bool> {
    let TaskEntry::Live(item) = state.task(item).unwrap() else {
        panic!("live")
    };
    item.body().steps().map(|step| step.done).collect()
}

#[test]
fn ticks_change_one_step_and_a_later_body_edit_wins_over_earlier_ticks() {
    use crate::body::StepId;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let body = "plan #abcd\n\n- [ ] write parser\n- [ ] add tests\n";
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create_with_body("Steps", body)));
    assert_eq!(done_steps(&state, task), [false, false]);

    let tick = |done| Change::StepDone {
        step: StepId::of("add tests"),
        done,
    };
    fixture.apply(&mut state, 0, 2_001, edit(task, tick(true)));
    assert_eq!(done_steps(&state, task), [false, true]);
    fixture.apply(&mut state, 0, 2_002, edit(task, tick(false)));
    assert_eq!(done_steps(&state, task), [false, false]);

    fixture.apply(&mut state, 0, 2_003, edit(task, tick(true)));
    fixture.apply(
        &mut state,
        0,
        2_004,
        edit(
            task,
            Change::Body("- [x] write parser\n- [ ] add tests".into()),
        ),
    );
    assert_eq!(done_steps(&state, task), [true, false]);
}

#[test]
fn ticks_do_not_depend_on_arrival_order() {
    use crate::body::StepId;
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    let created = fixture.apply(
        &mut author,
        0,
        2_000,
        create_with_body("Steps", "- [ ] a\n- [ ] b"),
    );
    let task = item_id(&created);
    let tick = fixture.apply(
        &mut author,
        0,
        2_001,
        edit(
            task,
            Change::StepDone {
                step: StepId::of("b"),
                done: true,
            },
        ),
    );
    let rewrite = fixture.apply(
        &mut author,
        0,
        2_002,
        edit(task, Change::Body("- [ ] a\n- [ ] b\n- [ ] c".into())),
    );
    assert_eq!(done_steps(&author, task), [false, false, false]);

    let mut peer = State::new();
    for event in [fixture.genesis.clone(), rewrite, tick, created] {
        peer.receive(event, crate::state::Trust::Stored).unwrap();
    }
    assert_eq!(done_steps(&peer, task), [false, false, false]);
}

#[test]
fn authors_cannot_write_duplicate_steps_or_tick_missing_ones() {
    use crate::body::StepId;
    use crate::validate::PolicyViolation;
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create_with_body("Steps", "- [ ] a")));
    assert!(matches!(
        state.check_policy(&edit(task, Change::Body("- [ ] x\n- [x] x".into()))),
        Err(PolicyViolation::Body(_))
    ));
    assert!(matches!(
        state.check_policy(&create_with_body("Dup", "- [ ] x\n- [ ] x")),
        Err(PolicyViolation::Body(_))
    ));
    assert!(matches!(
        state.check_policy(&create_with_body("Numbered", "- [ ] 2. x")),
        Err(PolicyViolation::Body(_))
    ));
    let missing = StepId::of("not there");
    assert_eq!(
        state.check_policy(&edit(
            task,
            Change::StepDone {
                step: missing,
                done: true
            }
        )),
        Err(PolicyViolation::UnknownStep(missing))
    );
}

#[test]
fn a_peer_body_with_duplicate_steps_folds_as_plain_markdown() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(
        &mut state,
        0,
        2_000,
        create_with_body("Dup", "- [ ] x\n- [ ] x"),
    ));
    assert_eq!(done_steps(&state, task), Vec::<bool>::new());
}

#[test]
fn the_review_level_of_an_item_is_a_register() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("work")));
    let review = |item: &crate::item::Task| item.review_level().map(ToString::to_string);
    let item_of = |state: &State| match state.task(task).unwrap() {
        TaskEntry::Live(item) => review(item),
        TaskEntry::Archived(_) => panic!("live"),
    };
    assert_eq!(item_of(&state), None);

    let level = |name: Option<&str>| Change::ReviewLevel(name.map(|name| name.parse().unwrap()));
    fixture.apply(&mut state, 0, 2_001, edit(task, level(Some("standard"))));
    assert_eq!(item_of(&state), Some("standard".to_string()));
    fixture.apply(&mut state, 0, 2_002, edit(task, level(None)));
    assert_eq!(item_of(&state), None);
}

#[test]
fn the_recovery_level_of_an_item_is_a_register_that_falls_back_to_the_policy() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("work")));
    let levels = |state: &State| match state.task(task).unwrap() {
        TaskEntry::Live(item) => (
            item.recovery_level().map(ToString::to_string),
            item.effective_recovery_level(&state.policy().unwrap().policy)
                .to_string(),
        ),
        TaskEntry::Archived(_) => panic!("live"),
    };
    assert_eq!(levels(&state), (None, "standard".to_string()));

    let level = |name: Option<&str>| Change::RecoveryLevel(name.map(|name| name.parse().unwrap()));
    fixture.apply(&mut state, 0, 2_001, edit(task, level(Some("none"))));
    assert_eq!(
        levels(&state),
        (Some("none".to_string()), "none".to_string())
    );
    fixture.apply(&mut state, 0, 2_002, edit(task, level(None)));
    assert_eq!(levels(&state), (None, "standard".to_string()));
}

#[test]
fn an_item_needs_a_title_when_created_and_when_edited() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task = item_id(&fixture.apply(&mut state, 0, 2_000, create("a")));
    assert_eq!(
        state.check_policy(&create("  ")),
        Err(crate::validate::PolicyViolation::EmptyTitle)
    );
    assert_eq!(
        state.check_policy(&edit(task, Change::Title(" \t".into()))),
        Err(crate::validate::PolicyViolation::EmptyTitle)
    );
    assert_eq!(
        state.check_policy(&edit(task, Change::Title("b".into()))),
        Ok(())
    );
}

#[test]
fn work_starts_on_a_finished_or_cancelled_task_only_once_it_is_open_again() {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_000, create("work"))
        .id()
        .into();
    for (at_ms, finished) in [(2_001, TaskState::Done), (2_003, TaskState::Cancelled)] {
        fixture.apply(&mut state, 0, at_ms, moved(task, finished));
        assert_eq!(
            state.ensure_unblocked(task),
            Err(Blocked::Finished {
                task,
                state: finished
            })
        );
        fixture.apply(&mut state, 0, at_ms + 1, moved(task, TaskState::Open));
        assert_eq!(state.ensure_unblocked(task), Ok(()));
    }
}
