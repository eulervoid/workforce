use tempfile::TempDir;
use wf_core::event::{Event, EventBody};
use wf_core::id::{EventId, TaskId};
use wf_core::state::{Disposition, State, Trust};
use wf_core::testing::*;
use wf_store::{
    Commit, EventStore, PendingChange, RedbStore, Replica, SNAPSHOT_INTERVAL, STORE_FORMAT,
    SnapshotChange, WF_VERSION,
};

fn open(directory: &TempDir) -> RedbStore {
    RedbStore::open(directory.path().join("store.redb")).unwrap()
}

fn new_replica(directory: &TempDir, fixture: &Fixture) -> Replica<RedbStore> {
    let mut replica = Replica::open(open(directory), fixture.workforce()).unwrap();
    replica.receive(fixture.genesis.clone()).unwrap();
    replica
}

fn add(replica: &mut Replica<RedbStore>, fixture: &Fixture, count: usize) -> Vec<EventId> {
    (0..count)
        .map(|index| {
            let now = 2_000 + replica.state().event_count() as u64;
            let event = replica
                .author(
                    &fixture.devices[0],
                    fixture.founder_actor(),
                    now,
                    create(&format!("task {index}")),
                )
                .unwrap();
            event.id()
        })
        .collect()
}

fn titles(state: &State) -> Vec<String> {
    state
        .ready_tasks()
        .iter()
        .map(|item| item.title().to_string())
        .collect()
}

#[test]
fn events_survive_reopening() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let expected = {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, 5);
        replica.state().clone()
    };
    let reopened = Replica::open(open(&directory), fixture.workforce()).unwrap();
    assert_eq!(reopened.state(), &expected);
    assert_eq!(reopened.store().log_since(0).unwrap().len(), 6);
}

#[test]
fn a_shared_state_stays_as_it_was_taken() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    add(&mut replica, &fixture, 1);
    let taken = replica.shared_state();
    add(&mut replica, &fixture, 2);
    assert_eq!(titles(&taken), ["task 0"]);
    assert_eq!(titles(replica.state()), ["task 0", "task 0", "task 1"]);
    assert_eq!(&*replica.shared_state(), replica.state());
}

#[test]
fn events_can_be_read_back_by_id_and_by_feed() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let ids = add(&mut replica, &fixture, 3);
    let store = replica.store();

    let found = store.event(&ids[1]).unwrap().unwrap();
    assert_eq!(found.id(), ids[1]);
    assert!(store.event(&EventId::of(b"missing")).unwrap().is_none());

    let author = fixture.devices[0].key();
    let all = store.feed_since(&author, 0).unwrap();
    assert_eq!(all, [fixture.genesis.id(), ids[0], ids[1], ids[2]]);
    let tail = store.feed_since(&author, 2).unwrap();
    assert_eq!(tail, ids[1..]);
    assert_eq!(store.log_len().unwrap(), 4);
    assert_eq!(store.log_id(0).unwrap(), Some(fixture.genesis.id()));
    let replayed = store.log_since(2).unwrap();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0].id(), ids[1]);
}

#[test]
fn one_commit_stores_events_pending_events_and_the_snapshot_together() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    let first = fixture.apply(&mut author, 0, 2_000, create("a"));
    let second = fixture.apply(&mut author, 0, 2_001, create("b"));
    let third = fixture.apply(&mut author, 0, 2_002, create("c"));

    let snapshot = vec![1];
    {
        let store = open(&directory);
        store
            .commit(Commit {
                append: &[fixture.genesis.clone(), first, second],
                pending: PendingChange::Update {
                    put: std::slice::from_ref(&third),
                    remove: &[],
                },
                snapshot: SnapshotChange::Replace(&snapshot),
            })
            .unwrap();
    }
    let store = open(&directory);
    assert_eq!(store.log_since(0).unwrap().len(), 3);
    assert_eq!(store.log_len().unwrap(), 3);
    assert_eq!(store.pending().unwrap().len(), 1);
    assert_eq!(store.snapshot().unwrap(), Some(snapshot));
}

#[test]
fn snapshots_are_written_atomically_with_events_and_replay_equals_refold() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let expected = {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, SNAPSHOT_INTERVAL + 20);
        assert!(replica.store().snapshot().unwrap().is_some());
        replica.state().clone()
    };

    let with_snapshot = Replica::open(open(&directory), fixture.workforce()).unwrap();
    assert_eq!(with_snapshot.state(), &expected);
    drop(with_snapshot);

    let refolded = Replica::refold(open(&directory), fixture.workforce()).unwrap();
    assert_eq!(refolded.state(), &expected);
    assert_eq!(titles(refolded.state()), titles(&expected));
}

#[test]
fn deleting_the_snapshot_changes_nothing() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let expected = {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, SNAPSHOT_INTERVAL + 5);
        replica.state().clone()
    };
    {
        let database = redb::Database::open(directory.path().join("store.redb")).unwrap();
        let transaction = database.begin_write().unwrap();
        transaction
            .open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
            .unwrap()
            .remove("snapshot")
            .unwrap();
        transaction.commit().unwrap();
    }
    let store = open(&directory);
    assert!(store.snapshot().unwrap().is_none());
    let replica = Replica::open(store, fixture.workforce()).unwrap();
    assert_eq!(replica.state(), &expected);
    assert!(
        replica.store().snapshot().unwrap().is_some(),
        "refolding writes a new snapshot"
    );
}

#[test]
fn unusable_snapshots_are_discarded_and_refolded() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let expected = {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, 10);
        replica.state().clone()
    };
    for garbage in [vec![], vec![9, 9, 9, 9], vec![0, 0, 0, 0, 0, 0, 0, 0]] {
        let store = open(&directory);
        store
            .commit(Commit {
                snapshot: SnapshotChange::Replace(&garbage),
                ..Commit::default()
            })
            .unwrap();
        let replica = Replica::open(store, fixture.workforce()).unwrap();
        assert_eq!(replica.state(), &expected);
    }
}

/// What a snapshot starts with: the formats and versions it was written by.
type SnapshotKey = (u32, u16, u32, String);

#[test]
fn a_snapshot_by_a_version_that_skipped_a_body_is_discarded_and_refolded() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let (task, current) = {
        let mut replica = new_replica(&directory, &fixture);
        let task = add(&mut replica, &fixture, 1)[0];
        drop(replica);
        let replica = Replica::refold(open(&directory), fixture.workforce()).unwrap();
        let snapshot = replica.store().snapshot().unwrap().unwrap();
        let key: SnapshotKey = wf_core::encoding::decode_leading(&snapshot).unwrap();
        (task, key)
    };
    // The state of a version that did not know the body: it has the event, not what it says.
    let mut skipped = fixture.state();
    let mut unread = open(&directory).event(&task).unwrap().unwrap();
    let body = wf_core::encoding::encode(&unread.content.body).unwrap();
    let (tag, payload) = wf_core::encoding::decode(&body).unwrap();
    unread.content.body = EventBody::Unknown { tag, payload };
    assert_eq!(unread.id(), task);
    skipped.receive(unread, Trust::Stored).unwrap();

    let open_with_snapshot = |key: &SnapshotKey| {
        let snapshot = wf_core::encoding::encode(&(key, &skipped, skipped.index())).unwrap();
        let store = open(&directory);
        store
            .commit(Commit {
                snapshot: SnapshotChange::Replace(&snapshot),
                ..Commit::default()
            })
            .unwrap();
        Replica::open(store, fixture.workforce()).unwrap()
    };
    let used = open_with_snapshot(&current);
    assert!(titles(used.state()).is_empty(), "a current one is used");
    drop(used);
    let (format, parser, fold, version) = current.clone();
    for key in [
        (format - 1, parser, fold, version.clone()),
        (format, parser - 1, fold, version.clone()),
        (format, parser, fold - 1, version.clone()),
        (format, parser, fold, "0.0.0-older".to_string()),
    ] {
        let replica = open_with_snapshot(&key);
        assert_eq!(titles(replica.state()), ["task 0"], "{key:?}");
        let rewritten = replica.store().snapshot().unwrap().unwrap();
        assert_eq!(
            wf_core::encoding::decode_leading::<SnapshotKey>(&rewritten).unwrap(),
            current,
            "refolding writes a snapshot of this version"
        );
    }
}

#[test]
fn a_store_of_an_older_event_version_is_refused_and_not_taken_for_damaged() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut content = fixture.genesis.content.clone();
    content.v = wf_core::event::EVENT_VERSION - 1;
    let old = Event::sign_content(content, &fixture.devices[0]).unwrap();
    open(&directory)
        .commit(Commit {
            append: &[old],
            ..Commit::default()
        })
        .unwrap();
    let path = directory.path().join("store.redb");
    let Err(error) = Replica::open_at(&path, fixture.workforce()) else {
        panic!("a store of an older event version opened");
    };
    assert_eq!(
        wf_core::error_chain(&error),
        format!(
            "this workforce was written by an older wf (event version {})",
            wf_core::event::EVENT_VERSION - 1
        )
    );
    let remedy = error.remedy().unwrap().to_string();
    assert!(remedy.contains("wf import --resign"), "{remedy}");
    assert!(!remedy.contains("away"), "{remedy}");
}

fn write_meta(directory: &TempDir, row: &str, value: &[u8]) {
    let database = redb::Database::open(directory.path().join("store.redb")).unwrap();
    let transaction = database.begin_write().unwrap();
    transaction
        .open_table(redb::TableDefinition::<&str, &[u8]>::new("meta"))
        .unwrap()
        .insert(row, value)
        .unwrap();
    transaction.commit().unwrap();
}

#[test]
fn a_store_of_another_format_is_refused_with_both_versions() {
    for (format, advice) in [
        (STORE_FORMAT - 1, "wf import --resign"),
        (STORE_FORMAT + 1, "use wf 9.8.7 or a newer one"),
    ] {
        let directory = TempDir::new().unwrap();
        drop(open(&directory));
        write_meta(&directory, "format", &format.to_le_bytes());
        write_meta(&directory, "written_by", b"9.8.7");
        // Refusing it changes nothing, so a second attempt says the same.
        for _ in 0..2 {
            let path = directory.path().join("store.redb");
            let Err(error) = Replica::open_at(&path, Fixture::new(1).workforce()) else {
                panic!("a store of format {format} opened");
            };
            let message = format!("{error}; {}", error.remedy().unwrap());
            for part in [
                &format!("store format {format}, written by wf 9.8.7"),
                &format!("this is wf {WF_VERSION}, which reads format {STORE_FORMAT}"),
                advice,
            ] {
                assert!(message.contains(part), "{message}");
            }
        }
    }
}

#[test]
fn a_stored_event_that_is_refused_now_is_kept_and_what_follows_it_still_counts() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    // Another version admitted a comment on an item that is not there.
    let ghost = TaskId::from_bytes([9; 32]);
    let refused = fixture.author(&author, 0, 2_000, comment(ghost, "lost"));
    author.replay(&refused).unwrap();
    let after = fixture.apply(&mut author, 0, 2_001, create("after"));
    open(&directory)
        .commit(Commit {
            append: &[fixture.genesis.clone(), refused.clone(), after],
            ..Commit::default()
        })
        .unwrap();

    // The first open folds the log, the second reads the snapshot it left.
    for _ in 0..2 {
        let mut replica = Replica::open(open(&directory), fixture.workforce()).unwrap();
        assert_eq!(titles(replica.state()), ["after"]);
        let flagged: Vec<(EventId, String)> = replica
            .state()
            .refused_events()
            .map(|(id, reason)| (id, reason.to_string()))
            .collect();
        assert_eq!(flagged.len(), 1);
        assert_eq!(flagged[0].0, refused.id());
        assert!(flagged[0].1.contains("unknown item"), "{}", flagged[0].1);
        let sent = replica.ids_after(&Default::default()).unwrap();
        assert!(sent.contains(&refused.id()), "a peer still gets it");
        let received = replica.receive(refused.clone()).unwrap();
        assert_eq!(received.disposition, Disposition::Duplicate);
    }
    let mut replica = Replica::open(open(&directory), fixture.workforce()).unwrap();
    add(&mut replica, &fixture, 1);
    assert_eq!(replica.state().equivocations().count(), 0);
    assert_eq!(titles(replica.state()), ["after", "task 0"]);
}

#[test]
fn a_stored_event_with_a_variant_this_version_lacks_does_not_keep_the_store_from_opening() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    let unread = fixture.apply(
        &mut author,
        0,
        2_000,
        // Tag 30 is `BundleMoved`; this payload is none.
        EventBody::Unknown {
            tag: 30,
            payload: vec![1, 2, 3],
        },
    );
    let after = fixture.apply(&mut author, 0, 2_001, create("after"));
    open(&directory)
        .commit(Commit {
            append: &[fixture.genesis.clone(), unread.clone(), after],
            ..Commit::default()
        })
        .unwrap();
    let replica = Replica::open(open(&directory), fixture.workforce()).unwrap();
    assert_eq!(titles(replica.state()), ["after"]);
    assert_eq!(
        replica.store().event(&unread.id()).unwrap(),
        Some(unread),
        "kept as it was written"
    );
}

#[test]
fn out_of_order_events_are_parked_and_survive_restarts() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    let first = fixture.apply(&mut author, 0, 2_000, create("a"));
    let second = fixture.apply(&mut author, 0, 2_001, create("b"));

    {
        let mut replica = new_replica(&directory, &fixture);
        let received = replica.receive(second.clone()).unwrap();
        assert_eq!(received.disposition, Disposition::Pending);
        assert_eq!(replica.store().pending().unwrap().len(), 1);
        assert_eq!(replica.store().log_since(0).unwrap().len(), 1);
    }
    {
        let mut replica = Replica::open(open(&directory), fixture.workforce()).unwrap();
        assert_eq!(
            replica.state().pending_events().count(),
            1,
            "parked events are restored"
        );
        let received = replica.receive(first).unwrap();
        assert_eq!(received.applied.len(), 2);
        assert!(replica.store().pending().unwrap().is_empty());
        assert_eq!(replica.store().log_since(0).unwrap().len(), 3);
        assert_eq!(replica.state(), &author);
    }
}

#[test]
fn duplicates_are_idempotent() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let event = replica
        .author(
            &fixture.devices[0],
            fixture.founder_actor(),
            2_000,
            create("a"),
        )
        .unwrap();
    let before = replica.state().clone();
    let received = replica.receive(event).unwrap();
    assert_eq!(received.disposition, Disposition::Duplicate);
    assert_eq!(replica.state(), &before);
    assert_eq!(replica.store().log_since(0).unwrap().len(), 2);
}

#[test]
fn invalid_events_are_refused_and_not_stored() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let mut forged = fixture.author(replica.state(), 0, 2_000, create("a"));
    forged.content.hlc = wf_core::hlc::Hlc::next_after(forged.content.hlc, 99_999).unwrap();
    assert!(replica.receive(forged).is_err());
    assert_eq!(replica.store().log_since(0).unwrap().len(), 1);

    let violation = replica.author(
        &fixture.devices[0],
        fixture.founder_actor(),
        2_001,
        create("  "),
    );
    assert!(matches!(violation, Err(wf_store::AuthorError::Policy(_))));
    assert_eq!(replica.store().log_since(0).unwrap().len(), 1);
}

#[test]
fn stored_events_decode_to_what_was_written() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let event: Event = replica
        .author(
            &fixture.devices[0],
            fixture.founder_actor(),
            2_000,
            EventBody::Unknown {
                tag: 1234,
                payload: vec![1, 2, 3],
            },
        )
        .unwrap();
    let stored = replica.store().event(&event.id()).unwrap().unwrap();
    assert_eq!(stored, event);
    stored.verify_signature().unwrap();
    let mut state = State::new();
    for stored in replica.store().log_since(0).unwrap() {
        state.receive(stored, Trust::Untrusted).unwrap();
    }
    assert_eq!(&state, replica.state());
}

/// Exit criterion: startup with 100k events stays under 100 ms with a snapshot.
/// Run with `cargo test --release -p wf-store -- --ignored --nocapture`.
#[test]
#[ignore = "slow; run in release mode"]
fn startup_with_100k_events_and_a_snapshot_is_fast() {
    use std::time::Instant;
    use wf_core::event::Change;

    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let store = open(&directory);
    let mut state = fixture.state();
    let mut batch = vec![fixture.genesis.clone()];
    let mut items = Vec::new();
    let mut now = 2_000u64;
    for index in 0..100_000usize {
        now += 1;
        let body = match (index % 10, items.last().copied()) {
            (0..=2, _) | (_, None) => {
                create_with_body(&format!("task {index}"), "see #zzzz and @ada")
            }
            (3..=5, Some(item)) => edit(item, Change::Title(format!("renamed {index}"))),
            (6..=7, Some(item)) => comment(item, "progress note @ada"),
            (_, Some(item)) => moved(item, TaskState::Active),
        };
        let event = fixture.author(&state, 0, now, body);
        state.receive(event.clone(), Trust::Stored).unwrap();
        if matches!(event.content.body, EventBody::TaskCreated(_)) {
            items.push(event.id().into());
        }
        batch.push(event);
        if batch.len() == 5_000 {
            store
                .commit(Commit {
                    append: &batch,
                    ..Commit::default()
                })
                .unwrap();
            batch.clear();
        }
    }
    store
        .commit(Commit {
            append: &batch,
            ..Commit::default()
        })
        .unwrap();

    let started = Instant::now();
    let replica = Replica::open(store, fixture.workforce()).unwrap();
    let first_open = started.elapsed();
    assert_eq!(replica.state(), &state);
    drop(replica);

    let started = Instant::now();
    let replica = Replica::open(open(&directory), fixture.workforce()).unwrap();
    let with_snapshot = started.elapsed();
    assert_eq!(replica.state().event_count(), 100_001);
    eprintln!("first open (full fold): {first_open:?}, open with snapshot: {with_snapshot:?}");
    assert!(with_snapshot.as_millis() < 100, "{with_snapshot:?}");
}

#[test]
fn both_branches_of_a_forked_feed_are_stored_and_replayed() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let mut branch_state = fixture.state();
    let branch_a = fixture.apply(&mut branch_state, 0, 2_000, create("a"));
    let mut other_state = fixture.state();
    let branch_b = fixture.apply(&mut other_state, 0, 2_001, create("b"));
    replica.receive(branch_a.clone()).unwrap();
    replica.receive(branch_b.clone()).unwrap();

    let author = fixture.devices[0].key();
    let stored = replica.store().feed_since(&author, 1).unwrap();
    assert_eq!(stored.len(), 2);
    assert_eq!(replica.state().equivocations().count(), 1);
    let expected = replica.state().clone();
    drop(replica);

    let reopened = Replica::refold(open(&directory), fixture.workforce()).unwrap();
    assert_eq!(reopened.state(), &expected);
}

#[test]
fn a_replica_refuses_to_write_on_a_forked_own_feed() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let mut other_state = fixture.state();
    let branch = fixture.apply(&mut other_state, 0, 2_001, create("elsewhere"));
    add(&mut replica, &fixture, 1);
    replica.receive(branch).unwrap();
    let result = replica.author(
        &fixture.devices[0],
        fixture.founder_actor(),
        9_000,
        create("more"),
    );
    assert!(matches!(
        result,
        Err(wf_store::AuthorError::OwnFeedEquivocated)
    ));
}

#[test]
fn a_store_of_another_workforce_is_refused() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, SNAPSHOT_INTERVAL + 5);
    }
    let other = Fixture::new(2).workforce();
    for result in [
        Replica::open(open(&directory), other),
        Replica::refold(open(&directory), other),
    ] {
        assert!(matches!(
            result,
            Err(wf_store::StoreError::WrongWorkforce { .. })
        ));
    }
}

#[test]
fn a_replica_expecting_a_workforce_refuses_the_genesis_of_another() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = Replica::open(open(&directory), Fixture::new(2).workforce()).unwrap();
    assert!(replica.receive(fixture.genesis.clone()).is_err());
    assert_eq!(replica.store().log_len().unwrap(), 0);
}

fn parent_with_items(directory: &TempDir, fixture: &Fixture, count: usize) -> Replica<RedbStore> {
    let mut parent = new_replica(directory, fixture);
    add(&mut parent, fixture, count);
    parent
}

#[test]
fn a_fork_is_created_complete_from_the_replica_it_was_made_from() {
    let parent_directory = TempDir::new().unwrap();
    let child_directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let parent = parent_with_items(&parent_directory, &fixture, 20);
    let founder = wf_core::identity::PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let genesis = fixture.fork(parent.state(), &founder, 90_000);

    let child = Replica::create_fork(
        open(&child_directory),
        genesis.clone(),
        &parent,
        &fixture.devices[0],
        90_001,
    )
    .unwrap();
    assert!(!child.state().history_incomplete());
    assert_eq!(
        child.state().event_count(),
        parent.state().event_count() + 1
    );
    assert_eq!(titles(child.state()), titles(parent.state()));
    drop(child);

    let reopened = Replica::open(open(&child_directory), genesis.id().into()).unwrap();
    assert!(!reopened.state().history_incomplete());
    assert_eq!(reopened.state().tasks().count(), 20);
}

/// Where every kind of unfinished work is when its workforce is forked, and what the fork says.
#[test]
fn tasks_that_were_worked_on_reviewed_or_merged_go_on_in_a_fork() {
    use wf_core::id::SessionId;
    use wf_core::identity::Actor;
    use wf_core::item::TaskState;
    use wf_core::review::ReviewStatus;
    use wf_core::session::{CommitId, Verdict};

    let (parent_directory, child_directory) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let fixture = Fixture::new(1);
    let mut parent = new_replica(&parent_directory, &fixture);
    let mut now = 2_000;
    let mut write = |parent: &mut Replica<RedbStore>, body: EventBody| -> EventId {
        now += 1;
        // The daemon moves a task for its sessions.
        let actor = if matches!(body, EventBody::TaskMoved(_)) {
            Actor::Daemon(fixture.founder.key())
        } else {
            fixture.founder_actor()
        };
        parent
            .author(&fixture.devices[0], actor, now, body)
            .unwrap()
            .id()
    };
    let commit = |byte: u8| CommitId::Git(format!("{byte:02x}").repeat(20).parse().unwrap());
    write(&mut parent, define_agent("coder"));

    // Each at work, then submitted at a commit of its own.
    let mut submitted = |parent: &mut Replica<RedbStore>, title: &str, byte: u8| -> TaskId {
        let task: TaskId = write(parent, create_reviewed(title, "manual")).into();
        let session: SessionId = write(parent, start_session("coder", task)).into();
        write(parent, moved(task, TaskState::Active));
        write(parent, moved(task, TaskState::Review));
        write(parent, submit_session(session, commit(byte)));
        task
    };
    let in_review = submitted(&mut parent, "in review", 1);
    let approved = submitted(&mut parent, "approved", 2);
    let landed = submitted(&mut parent, "merged, not moved yet", 3);
    let sent_back = submitted(&mut parent, "sent back", 4);
    let again = submitted(&mut parent, "worked on again", 5);
    write(&mut parent, verdict(approved, commit(2), Verdict::Approve));
    write(&mut parent, verdict(landed, commit(3), Verdict::Approve));
    write(&mut parent, merged(landed, commit(3), commit(30)));
    write(&mut parent, change_request(sent_back, "Add tests"));
    let changes = verdict(sent_back, commit(4), Verdict::RequestChanges);
    write(&mut parent, changes);
    write(&mut parent, change_request(again, "Add tests"));
    let changes = verdict(again, commit(5), Verdict::RequestChanges);
    write(&mut parent, changes);
    write(&mut parent, start_session("coder", again));
    write(&mut parent, moved(again, TaskState::Active));
    let started: TaskId = write(&mut parent, create("just started")).into();
    write(&mut parent, start_session("coder", started));
    write(&mut parent, moved(started, TaskState::Active));
    let untouched: TaskId = write(&mut parent, create("not started")).into();
    let status = parent.state().review_status(approved);
    assert!(
        matches!(status, Some(ReviewStatus::Approved { .. })),
        "{status:?}"
    );

    let founder = wf_core::identity::PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let genesis = fixture.fork(parent.state(), &founder, 90_000);
    let child = Replica::create_fork(
        open(&child_directory),
        genesis,
        &parent,
        &fixture.devices[0],
        90_001,
    )
    .unwrap();

    let said = |task: TaskId| -> Vec<String> {
        let item = child.state().task_including_archived(task).unwrap().item();
        let comments = item.comments().keys();
        comments
            .filter_map(|id| {
                let event = child.store().event(&EventId::from(*id)).unwrap().unwrap();
                if event.content.actor == fixture.founder_actor() {
                    return None;
                }
                let EventBody::Commented(comment) = event.content.body else {
                    panic!("the event of a comment is a `Commented`");
                };
                Some(comment.text)
            })
            .collect()
    };
    for (task, to, was, last_commit) in [
        (in_review, TaskState::Open, "was in review", Some(1)),
        (approved, TaskState::Open, "was being merged", Some(2)),
        (landed, TaskState::Done, "was being merged", Some(3)),
        (sent_back, TaskState::Open, "was open", Some(4)),
        (again, TaskState::Open, "was being worked on", Some(5)),
        (started, TaskState::Open, "was being worked on", None),
    ] {
        let forked = child.state().task_including_archived(task).unwrap();
        assert_eq!(forked.state(), to, "{}", forked.title());
        let said = said(task);
        let [why] = said.as_slice() else {
            panic!("one comment says why, not {said:?}");
        };
        assert!(why.contains(was), "{why}");
        match last_commit {
            Some(byte) => assert!(why.contains(&commit(byte).to_string()), "{why}"),
            None => assert!(!why.contains("commit"), "{why}"),
        }
    }
    assert!(said(untouched).is_empty(), "nothing happened to it");
    let ready: Vec<TaskId> = child
        .state()
        .ready_tasks()
        .iter()
        .map(|task| task.id())
        .collect();
    for task in [in_review, approved, sent_back, again, started, untouched] {
        assert!(ready.contains(&task), "a session can start on it");
    }
}

#[test]
fn a_fork_cannot_be_created_from_a_replica_that_lacks_its_history() {
    let parent_directory = TempDir::new().unwrap();
    let child_directory = TempDir::new().unwrap();
    let other_directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let parent = parent_with_items(&parent_directory, &fixture, 5);
    let founder = wf_core::identity::PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let genesis = fixture.fork(parent.state(), &founder, 90_000);

    let behind = new_replica(&other_directory, &fixture);
    let result = Replica::create_fork(
        open(&child_directory),
        genesis,
        &behind,
        &fixture.devices[0],
        90_001,
    );
    assert!(matches!(
        result,
        Err(wf_store::ForkError::HistoryIncomplete)
    ));
}

#[test]
#[ignore = "slow; run in release mode"]
fn forking_a_workforce_with_20k_events_from_a_local_replica_is_fast() {
    let parent_directory = TempDir::new().unwrap();
    let child_directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut parent = new_replica(&parent_directory, &fixture);
    let mut batch = Vec::new();
    let mut state = parent.state().clone();
    for index in 0..20_000u64 {
        let event = fixture.author(&state, 0, 2_000 + index, create(&format!("t{index}")));
        state.receive(event.clone(), Trust::Stored).unwrap();
        batch.push(event);
    }
    parent.receive_batch(batch).unwrap();
    let founder = wf_core::identity::PrincipalSigner::from_bytes(&[1; 32]).unwrap();
    let genesis = fixture.fork(parent.state(), &founder, 90_000_000);

    let started = std::time::Instant::now();
    let child = Replica::create_fork(
        open(&child_directory),
        genesis,
        &parent,
        &fixture.devices[0],
        90_001,
    )
    .unwrap();
    let elapsed = started.elapsed();
    println!(
        "forked {} events in {elapsed:?}",
        child.state().event_count()
    );
    assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
}

/// A store whose writes can be made to fail and are counted.
struct Flaky {
    inner: RedbStore,
    failing: std::cell::Cell<bool>,
    commits: std::cell::Cell<usize>,
}

impl EventStore for Flaky {
    fn event(&self, id: &EventId) -> Result<Option<Event>, wf_store::StoreError> {
        self.inner.event(id)
    }
    fn feed_since(
        &self,
        author: &wf_core::identity::DeviceKey,
        after_seq: u64,
    ) -> Result<Vec<EventId>, wf_store::StoreError> {
        self.inner.feed_since(author, after_seq)
    }
    fn log_len(&self) -> Result<u64, wf_store::StoreError> {
        self.inner.log_len()
    }
    fn log_id(&self, position: u64) -> Result<Option<EventId>, wf_store::StoreError> {
        self.inner.log_id(position)
    }
    fn log_page(&self, position: u64, limit: usize) -> Result<Vec<Event>, wf_store::StoreError> {
        self.inner.log_page(position, limit)
    }
    fn pending(&self) -> Result<Vec<Event>, wf_store::StoreError> {
        self.inner.pending()
    }
    fn snapshot(&self) -> Result<Option<Vec<u8>>, wf_store::StoreError> {
        self.inner.snapshot()
    }
    fn commit(&self, commit: Commit<'_>) -> Result<(), wf_store::StoreError> {
        if self.failing.get() {
            return Err(wf_store::StoreError::Inconsistent("disk full".into()));
        }
        self.commits.set(self.commits.get() + 1);
        self.inner.commit(commit)
    }
}

#[test]
fn a_failed_write_marks_the_replica_for_reopening() {
    let fixture = Fixture::new(1);
    let store = Flaky {
        inner: RedbStore::in_memory().unwrap(),
        failing: std::cell::Cell::new(false),
        commits: std::cell::Cell::new(0),
    };
    let mut replica = Replica::open(store, fixture.workforce()).unwrap();
    replica.receive(fixture.genesis.clone()).unwrap();
    assert_eq!(replica.failed_write(), None);

    replica.store().failing.set(true);
    let result = replica.author(
        &fixture.devices[0],
        fixture.founder_actor(),
        2_000,
        create("never stored"),
    );
    assert!(result.is_err());
    assert!(replica.failed_write().is_some());
    assert_eq!(replica.store().log_len().unwrap(), 1);
}

#[test]
fn opening_with_many_pending_events_commits_them_together() {
    const PENDING: usize = 2_000;
    let fixture = Fixture::new(1);
    let mut author = fixture.state();
    let _missing = fixture.apply(&mut author, 0, 2_000, create("missing"));
    let waiting: Vec<Event> = (0..PENDING)
        .map(|index| {
            fixture.apply(
                &mut author,
                0,
                2_001 + index as u64,
                create(&format!("task {index}")),
            )
        })
        .collect();
    let store = Flaky {
        inner: RedbStore::in_memory().unwrap(),
        failing: std::cell::Cell::new(false),
        commits: std::cell::Cell::new(0),
    };
    store
        .commit(Commit {
            append: std::slice::from_ref(&fixture.genesis),
            pending: PendingChange::Update {
                put: &waiting,
                remove: &[],
            },
            snapshot: SnapshotChange::Keep,
        })
        .unwrap();
    store.commits.set(0);

    let replica = Replica::open(store, fixture.workforce()).unwrap();
    assert_eq!(replica.state().pending_events().count(), PENDING);
    // The pending events in one commit, and at most the snapshot of what was replayed.
    assert!(replica.store().commits.get() <= 2);
}

#[test]
fn own_events_are_not_judged_by_the_clock_after_it_went_back() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let mut replica = new_replica(&directory, &fixture);
    let ten_hours_ms = 10 * 60 * 60 * 1_000;
    let far_ahead = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + ten_hours_ms;
    for now in [far_ahead, 2_000] {
        replica
            .author(
                &fixture.devices[0],
                fixture.founder_actor(),
                now,
                create("a"),
            )
            .unwrap();
    }
    assert_eq!(replica.state().event_count(), 3);
}

#[test]
fn a_stored_pending_event_that_admission_refuses_is_dropped_on_open() {
    let directory = TempDir::new().unwrap();
    let fixture = Fixture::new(1);
    let foreign = Fixture::new(2);
    {
        let mut replica = new_replica(&directory, &fixture);
        add(&mut replica, &fixture, 1);
        replica
            .store()
            .commit(Commit {
                append: &[],
                pending: PendingChange::Update {
                    put: std::slice::from_ref(&foreign.genesis),
                    remove: &[],
                },
                snapshot: SnapshotChange::Keep,
            })
            .unwrap();
        assert_eq!(replica.store().pending().unwrap().len(), 1);
    }
    let reopened = Replica::open(open(&directory), fixture.workforce()).unwrap();
    assert!(reopened.store().pending().unwrap().is_empty());
    assert_eq!(reopened.state().pending_events().count(), 0);
    assert_eq!(reopened.store().log_since(0).unwrap().len(), 2);
}

/// The removal of a device arrives after what the device wrote without the removal having seen it:
/// alone, in a batch, or between two starts.
#[test]
fn a_removal_that_arrives_late_makes_void_what_the_store_holds() {
    let fixture = Fixture::new(2);
    let state = fixture.state();
    let void = fixture.author(&state, 1, 2_000, create("void"));
    let body = fixture.remove_device(0, fixture.devices[1].key());
    let removal = fixture.author(&state, 0, 2_001, body);
    let mut expected = fixture.state();
    for event in [&removal, &void] {
        expected.receive(event.clone(), Trust::Untrusted).unwrap();
    }

    let in_turn = TempDir::new().unwrap();
    let mut replica = new_replica(&in_turn, &fixture);
    replica.receive(void.clone()).unwrap();
    assert_eq!(titles(replica.state()), ["void"]);
    replica.receive(removal.clone()).unwrap();
    assert_eq!(replica.state(), &expected);

    let in_a_batch = TempDir::new().unwrap();
    let mut batched = new_replica(&in_a_batch, &fixture);
    (batched.receive_batch(vec![void.clone(), removal.clone()])).unwrap();
    assert_eq!(batched.state(), &expected);

    // A void event is stored and sent on as any other.
    let author = fixture.devices[1].key();
    assert_eq!(replica.store().feed_since(&author, 0).unwrap(), [void.id()]);
    drop(replica);
    let reopened = Replica::open(open(&in_turn), fixture.workforce()).unwrap();
    assert_eq!(reopened.state(), &expected);
    drop(reopened);
    let refolded = Replica::refold(open(&in_turn), fixture.workforce()).unwrap();
    assert_eq!(refolded.state(), &expected);
}
