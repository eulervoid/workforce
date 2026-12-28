//! Dashboard tests: refresh.

use super::support::*;
use crate::dashboard::app::{Effect, Status};
use crate::dashboard::snapshot::{Detail, InboxEntry, Snapshot};
use ratatui::crossterm::event::KeyCode;
use wf_core::id::{SessionId, TaskId};

#[test]
fn a_failure_of_a_refresh_does_not_replace_the_failure_of_an_action() {
    let mut app = app();
    app.action_failed(&anyhow::anyhow!("no such item"), NOW_MS);
    app.refresh_failed(&anyhow::anyhow!("daemon gone"));
    app.transcript_failed(&anyhow::anyhow!("malformed line"));
    assert!(matches!(app.status, Some(Status::ActionFailed { .. })));
}

#[test]
fn keys_ignore_what_is_in_view_for_another_detail() {
    let mut app = app();
    let parse = TaskId::from_bytes([1; 32]);
    let spans = TaskId::from_bytes([2; 32]);
    let session = SessionId::from_bytes([11; 32]);
    app.open_task(spans);
    // The snapshot still has the item that was open before.
    let mut snapshot = snapshot();
    snapshot.in_view = Some(task_in_view(parse, "previous\n".to_owned(), Some(session)));
    app.refresh(snapshot);
    assert_eq!(app.in_view_of(&Detail::Task(spans)), None);
    press(&mut app, KeyCode::Char('l'));
    assert_eq!(app.wanted().detail, Some(Detail::Diff(spans)));
}

#[test]
fn a_selection_key_that_does_not_move_keeps_the_details_beside_the_list() {
    let mut app = app();
    app.resize(130, 24);
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Esc);
    assert!(app.list_has_keys());
    let opened = app.stack().clone();
    assert!(!opened.is_empty());
    // At the top, k goes nowhere.
    press(&mut app, KeyCode::Char('k'));
    assert_eq!(app.stack(), &opened);
    press(&mut app, KeyCode::Char('j'));
    assert!(app.stack().is_empty());
}

#[test]
fn a_verdict_carries_the_commit_the_diff_on_screen_shows() {
    let mut app = diff_app();
    let archive = TaskId::from_bytes([3; 32]);
    press(&mut app, KeyCode::Char('R'));
    assert!(matches!(
        press(&mut app, KeyCode::Char('a')),
        Some(Effect::Approve { reviewed, .. }) if reviewed == Some(work_commit())
    ));
    // Work without commits is reviewed as submitted without a commit.
    app.diff_on_top_mut()
        .unwrap()
        .read(Ok(crate::dashboard::diff::TaskWork {
            commit: work_commit(),
            changes: crate::dashboard::diff::Changes::NoCommits,
            uncommitted: None,
        }));
    press(&mut app, KeyCode::Char('R'));
    assert_eq!(
        press(&mut app, KeyCode::Char('a')),
        Some(Effect::Approve {
            item: archive,
            reviewed: None,
            comments: Vec::new()
        })
    );
}

#[test]
fn drafts_that_were_posted_before_a_failure_are_not_drafts_any_more() {
    let mut app = diff_app();
    let archive = TaskId::from_bytes([3; 32]);
    let draft = |text: &str| crate::dashboard::diff::LineComment {
        kind: wf_core::event::CommentKind::Plain,
        lines: wf_core::event::LineAnchor {
            commit: work_commit(),
            path: "src/lib.rs".to_owned(),
            side: wf_core::event::DiffSide::New,
            first: 1,
            last: 1,
            quote: String::new(),
        },
        text: text.to_owned(),
    };
    for text in ["First draft", "Second draft", "Third draft"] {
        app.drafted(archive, draft(text), None);
    }
    assert!(screen(&mut app, 80, 24).contains("First draft"));
    app.drafts_posted(archive, 2);
    let shown = screen(&mut app, 80, 24);
    assert!(shown.contains("Third draft"), "{shown}");
    assert!(!shown.contains("First draft"), "{shown}");
    assert!(!shown.contains("Second draft"), "{shown}");
}

#[test]
fn the_dashboard_waits_on_as_many_things_as_wf_status_and_shows_the_machine_faults_and_lost_pushes()
{
    use crate::dashboard::snapshot::{Sources, Wanted};
    use wf_core::inbox::InboxKind;
    use wf_core::testing::*;
    use wf_daemon::{
        CannotMerge, ForgeUnusable, HarnessAtFault, MachineFaults, MissingTarget,
        OriginUnreachable, OutOfSpace, PushNotOnOrigin, RewrittenOrigin, UnrelatedTarget,
    };

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let mut apply = |state: &mut wf_core::state::State, body| {
        let event = fixture.author(state, 0, 2_000, body);
        state
            .receive(event.clone(), wf_core::state::Trust::Untrusted)
            .unwrap();
        events.push(event.clone());
        event
    };
    let item: TaskId = apply(&mut state, create("Held")).id().into();
    apply(&mut state, blocker(item, "which database?"));
    // Two pushes from the same tip: the later one lost.
    let commit = |byte: u8| -> wf_core::session::CommitId {
        let text: String = std::iter::repeat_n(format!("{byte:02x}"), 20).collect();
        wf_core::session::CommitId::Git(text.parse().unwrap())
    };
    let daemon = wf_core::identity::Actor::Daemon(fixture.founder.key());
    for (now_ms, pushed) in [(2_100, 11), (2_200, 12)] {
        let event = fixture.author_as(
            &state,
            0,
            daemon.clone(),
            now_ms,
            target_moved(commit(pushed), commit(10)),
        );
        state
            .receive(event.clone(), wf_core::state::Trust::Untrusted)
            .unwrap();
        events.push(event);
    }
    let unrelated_target = UnrelatedTarget {
        target: main_branch(),
        branch: commit(21),
        tip: commit(11),
        since_ms: 1_000,
    };
    let faults = MachineFaults {
        unrelated_targets: vec![unrelated_target],
        missing_targets: vec![MissingTarget {
            target: branch("release"),
            since_ms: 1_000,
        }],
        out_of_space: Some(OutOfSpace {
            since_ms: 1_000,
            what: "the event log".to_owned(),
        }),
        harnesses: [(
            "claude".parse().unwrap(),
            HarnessAtFault {
                fault: wf_core::session::HarnessFault::LoginLapsed,
                since_ms: 1_000,
                last_ms: 1_000,
                retry: wf_daemon::Retry::At(2_000),
                what: "not logged in".to_owned(),
            },
        )]
        .into(),
        origin_unreachable: Some(OriginUnreachable {
            since_ms: 1_000,
            what: "Could not resolve host: github.com".to_owned(),
        }),
        rewritten_origins: vec![RewrittenOrigin {
            target: main_branch(),
            origin: commit(31),
            tip: commit(11),
            since_ms: 1_000,
        }],
        forge_unusable: Some(ForgeUnusable {
            since_ms: 1_000,
            what: "`gh` is not logged in to GitHub; run `gh auth login`".to_owned(),
        }),
        pushes_not_on_origin: vec![PushNotOnOrigin {
            target: main_branch(),
            commit: commit(41),
            tip: commit(11),
            since_ms: 1_000,
        }],
        cannot_merge: vec![CannotMerge {
            item,
            commit: commit(51),
            why: "error: 1Password: the agent is locked".to_owned(),
            since_ms: 1_000,
            failures: 3,
            retry_ms: 2_000,
        }],
        config: Some(wf_daemon::ConfigAtFault {
            fault: wf_daemon::ConfigFault::Unreadable {
                what: "config.toml:3: unknown field `allow_wrte`".to_owned(),
            },
            since_ms: 1_000,
        }),
        no_git_identity: Some(wf_daemon::NoGitIdentity {
            key: "user.email".to_owned(),
            since_ms: 1_000,
        }),
    };
    let graph = state.dependency_graph();
    let inbox = state.inbox(fixture.founder.key());
    let sources = Sources {
        removed_by: None,
        state: &state,
        graph: &graph,
        inbox: &inbox,
        detail_events: &[],
        comment_texts: &Default::default(),
        event: &|id| events.iter().find(|event| event.id() == id).cloned(),
        own: fixture.devices[0].key(),
        merges: &[],
        machine_faults: &faults,
        now_ms: 3_000,
        detail_width: 80,
    };
    let snapshot = Snapshot::take(&sources, &[], &[], None, Vec::new(), Wanted::default());
    let own = fixture.devices[0].key();
    let kept = crate::view::DaemonKept {
        held: &[],
        machine_faults: &faults,
        merges: &[],
    };
    let in_inbox = crate::view::inbox_views(&state, own, kept).len();
    assert_eq!(snapshot.waiting.len(), in_inbox);
    assert_eq!(
        crate::view::waiting_on_you(&state, own, kept),
        in_inbox,
        "the count is of the entries, none of them a mention"
    );
    assert_eq!(snapshot.waiting.len(), 13);
    assert!(snapshot.waiting.iter().any(|entry| matches!(
        entry,
        InboxEntry::MissingTarget { target, what, .. }
            if *target == branch("release") && what.contains("git push wf release")
    )));
    assert!(snapshot.waiting.iter().any(|entry| matches!(
        entry,
        InboxEntry::Notice { item: held, kind: InboxKind::CannotMerge, what }
            if held.id == item && what.contains("1Password") && what.contains("3 times")
    )));
    let in_inbox: Vec<_> = crate::view::inbox_views(&state, own, kept)
        .into_iter()
        .filter(|entry| entry.kind == InboxKind::CannotMerge)
        .map(|entry| (entry.item, entry.title))
        .collect();
    assert_eq!(in_inbox, [(Some(item.into()), "Held".to_string())]);
    // While it is tried again, the entry says so instead of when it will be.
    let merging = [wf_daemon::MergeProgress {
        item,
        step: wf_daemon::MergeStep::Merging,
    }];
    let trying = Snapshot::take(
        &Sources {
            removed_by: None,
            merges: &merging,
            ..sources
        },
        &[],
        &[],
        None,
        Vec::new(),
        Wanted::default(),
    );
    assert!(trying.waiting.iter().any(|entry| matches!(
        entry,
        InboxEntry::Notice { kind: InboxKind::CannotMerge, what, .. }
            if what.contains("is being tried again now") && !what.contains("tried again at")
    )));
    assert!(snapshot.waiting.iter().any(|entry| matches!(
        entry,
        InboxEntry::UnrelatedTarget { branch, .. } if *branch == commit(21)
    )));
    assert!(snapshot.waiting.iter().any(|entry| matches!(
        entry,
        InboxEntry::RewrittenOrigin { origin, .. } if *origin == commit(31)
    )));
    let lost: Vec<_> = snapshot
        .waiting
        .iter()
        .filter_map(|entry| {
            let InboxEntry::LostPush { commit, .. } = entry else {
                return None;
            };
            Some(*commit)
        })
        .collect();
    assert_eq!(
        lost,
        [commit(12), commit(41)],
        "and the push to wf in origin mode"
    );
    let titles: Vec<&str> = snapshot
        .waiting
        .iter()
        .filter_map(|entry| {
            let InboxEntry::MachineFault { title, .. } = entry else {
                return None;
            };
            Some(title.as_str())
        })
        .collect();
    assert_eq!(
        titles,
        [
            "The disk is full",
            "The machine config cannot be read",
            "Git has no `user.email` on this machine",
            "The origin cannot be reached",
            "Pull requests cannot be followed at the origin",
            "The login of claude has lapsed"
        ]
    );
}

#[test]
fn the_items_list_holds_the_items_found_in_titles_or_after_slashes_in_the_full_text() {
    use crate::dashboard::snapshot::{Listing, Sources, TaskListing, Wanted};
    use wf_core::search::Query;
    use wf_core::testing::*;

    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let mut events = Vec::new();
    let mut apply = |state: &mut wf_core::state::State, body| {
        let event = fixture.author(state, 0, 2_000, body);
        state
            .receive(event.clone(), wf_core::state::Trust::Untrusted)
            .unwrap();
        events.push(event.clone());
        event
    };
    apply(&mut state, create("Nudges in the title"));
    apply(&mut state, create_with_body("Body", "about nudges"));
    let remarked: TaskId = apply(&mut state, create("Remarked")).id().into();
    apply(&mut state, comment(remarked, "nudges here"));
    apply(&mut state, create("Unrelated"));
    let graph = state.dependency_graph();
    let inbox = state.inbox(fixture.founder.key());
    let sources = Sources {
        removed_by: None,
        state: &state,
        graph: &graph,
        inbox: &inbox,
        detail_events: &[],
        comment_texts: &crate::view::comment_texts(&events),
        event: &|_| None,
        own: fixture.devices[0].key(),
        merges: &[],
        machine_faults: &Default::default(),
        now_ms: 3_000,
        detail_width: 80,
    };
    let titles = |search: &str| {
        let wanted = Wanted {
            detail: None,
            listing: Some(Listing::Tasks(TaskListing {
                grouping: crate::cli::TaskGrouping::State,
                order: crate::cli::TaskOrder::Priority,
                search: {
                    let (searched, words) = crate::dashboard::app::tasks_filter(search);
                    Query::parse(words, searched)
                },
            })),
        };
        let snapshot = Snapshot::take(&sources, &[], &[], None, Vec::new(), wanted);
        let mut titles: Vec<String> = snapshot
            .items
            .iter()
            .flat_map(|group| group.tasks.iter().map(|item| item.title.clone()))
            .collect();
        titles.sort();
        titles
    };
    assert_eq!(titles("NUDGES"), ["Nudges in the title"]);
    assert_eq!(
        titles("//NUDGES"),
        ["Body", "Nudges in the title", "Remarked"]
    );
    assert_eq!(titles("// nudges here"), ["Remarked"]);
    assert!(titles("nudges here").is_empty());
    assert_eq!(titles("").len(), 4);
}
