//! What the policy leaves out of the history: the commits of a submission it refuses, and the
//! messages of what lands.

use crate::event::{CommentKind, Commented, EventBody};
use crate::history::WrittenCommit;
use crate::id::{CommentId, HashId, SessionId, TaskId};
use crate::item::Task;
use crate::session::{CommitId, GitOid};
use crate::state::{State, Trust};
use crate::testing::*;

const BRANCH: &str = "wf/k3f7abcdefgh";

struct Scene {
    fixture: Fixture,
    state: State,
    task: TaskId,
    session: SessionId,
}

/// A task with a comment and a session of `@ada/coder`, under a policy with `attribution` and
/// `task_reference`.
fn scene(attribution: &str, task_reference: &str, title: impl FnOnce(&str) -> String) -> Scene {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let source = crate::policy::DEFAULT_POLICY_TOML.replace(
        "[merge]\n",
        &format!(
            "[commits]\nattribution = \"{attribution}\"\n\n\
             [merge]\ntask_reference = \"{task_reference}\"\n"
        ),
    );
    let policy = fixture.policy_set(&state, 0, 1_500, &fixture.founder, &source);
    fixture.apply(&mut state, 0, 1_500, policy);
    fixture.apply(&mut state, 0, 1_600, define_agent("coder"));
    let other: TaskId = fixture
        .apply(&mut state, 0, 1_700, create("other"))
        .id()
        .into();
    let title = title(&other.short());
    let task: TaskId = fixture
        .apply(&mut state, 0, 1_800, create(&title))
        .id()
        .into();
    let session = fixture
        .apply(&mut state, 0, 1_900, start_session("coder", task))
        .id()
        .into();
    Scene {
        fixture,
        state,
        task,
        session,
    }
}

impl Scene {
    fn task(&self) -> &Task {
        self.state.task_including_archived(self.task).unwrap()
    }

    fn id(&self) -> String {
        HashId::short(&self.task)
    }

    /// What of `message` is refused.
    fn refused(&self, message: &str) -> Vec<String> {
        self.state
            .refused_commits(&[by("Ada", message)], BRANCH)
            .into_iter()
            .flat_map(|commit| commit.in_message)
            .collect()
    }
}

fn by(name: &str, message: &str) -> WrittenCommit {
    WrittenCommit {
        id: CommitId::Git(GitOid::from_bytes([7; 20])),
        author: name.into(),
        committer: name.into(),
        message: message.into(),
    }
}

const HARNESS: &str = "Co-Authored-By: Claude <noreply@anthropic.com>";

#[test]
fn nothing_is_refused_as_long_as_the_policy_leaves_nothing_out() {
    let scene = scene("agent", "included", |_| "Parse".into());
    let message = format!("Parse, for #{} by @ada/coder\n\n{HARNESS}", scene.id());
    assert_eq!(
        scene
            .state
            .refused_commits(&[by("@ada/coder", &message)], BRANCH),
        []
    );
}

#[test]
fn a_reference_to_an_item_or_a_comment_is_refused_and_an_unrelated_number_passes() {
    let mut scene = scene("agent", "omitted", |_| "Parse".into());
    let written: CommentId = scene
        .fixture
        .apply(&mut scene.state, 0, 2_000, comment(scene.task, "a report"))
        .id()
        .into();
    let (task, comment) = (scene.id(), written.short());
    assert_eq!(scene.refused(&format!("Fix #{task}")), [format!("#{task}")]);
    assert_eq!(
        scene.refused(&format!("Fix it\n\nCloses:#{task}/{comment}, `#{task}`")),
        [format!("#{task}/{comment}"), format!("#{task}")]
    );
    assert_eq!(
        scene.refused(&format!("Merge branch 'main' into {BRANCH}")),
        [BRANCH]
    );
    for passes in [
        "Fix #123 and #4567, owner/repo#22 and #zzzzzz",
        "See https://example.com/#anchor",
    ] {
        assert_eq!(scene.refused(passes), Vec::<String>::new(), "{passes}");
    }
    // What agents write of themselves is for `attribution` to leave out.
    assert_eq!(
        scene.refused(&format!("By @ada/coder\n\n{HARNESS}")),
        Vec::<String>::new()
    );
}

#[test]
fn an_agents_mention_and_the_trailer_of_a_harness_are_refused_and_people_pass() {
    let scene = scene("principal", "included", |_| "Parse".into());
    let session = scene.session.short();
    assert_eq!(
        scene.refused(&format!("By @ada/coder, @coder and @ada/coder/{session}")),
        [
            "@ada/coder".to_string(),
            "@coder".to_string(),
            format!("@ada/coder/{session}")
        ]
    );
    for trailer in [
        HARNESS,
        "co-authored-by: Codex <noreply@openai.com>",
        "Co-authored-by: opencode <123+opencode@users.noreply.github.com>",
    ] {
        assert_eq!(scene.refused(&format!("Parse\n\n{trailer}\n")), [trailer]);
    }
    for passes in [
        "Thanks to @ada, me@coder.example and @nobody",
        "Parse\n\nCo-Authored-By: Grace <7+grace@users.noreply.github.com>",
        "Parse\n\nCo-Authored-By: Claude Monet <claude@example.com>",
    ] {
        assert_eq!(scene.refused(passes), Vec::<String>::new(), "{passes}");
    }
    assert_eq!(
        scene.refused(&format!("Fix #{}", scene.id())),
        Vec::<String>::new()
    );
}

#[test]
fn a_commit_an_agent_made_under_its_own_name_is_refused_when_commits_are_the_principals() {
    let scene = scene("principal", "included", |_| "Parse".into());
    let refused = scene
        .state
        .refused_commits(&[by("Ada", "one"), by("@ada/coder", "two\n\nmore")], BRANCH);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].subject, "two");
    assert!(refused[0].by_agent && refused[0].in_message.is_empty());
}

#[test]
fn a_merge_names_the_task_only_when_the_history_does() {
    let title =
        |other: &str| format!("Follow up (#{other}), as @ada/coder said in #{other}: units");
    let scene_with = scene("agent", "included", title);
    let named = scene_with.state.merge_message(scene_with.task(), BRANCH);
    assert_eq!(
        named,
        format!("Merge #{}: {}", scene_with.id(), scene_with.task().title())
    );
    let without_tasks = scene("agent", "omitted", title);
    assert_eq!(
        without_tasks
            .state
            .merge_message(without_tasks.task(), BRANCH),
        "Merge: Follow up, as @ada/coder said in: units"
    );
    let only_a_reference = scene("agent", "omitted", |other| format!("#{other}"));
    assert_eq!(
        only_a_reference
            .state
            .merge_message(only_a_reference.task(), BRANCH),
        "Merge"
    );
}

#[test]
fn a_text_without_what_is_left_out_keeps_its_markdown() {
    let scene = scene("principal", "omitted", |_| "Parse".into());
    let id = scene.id();
    let text = format!(
        "Goes on from #{id}, and (see #{id}) reads `a[]`.\n\n\
         - [ ] parse  it (#{id}), then\n  - #{id}: `call()` #{id}\n#{id}\n\
         \x20   indented code #123"
    );
    assert_eq!(
        scene.state.without_left_out(&text, BRANCH),
        "Goes on from, and (see) reads `a[]`.\n\n\
         - [ ] parse  it, then\n  - `call()`\n\
         \x20   indented code #123"
    );
}

#[test]
fn the_squashed_commit_has_the_agents_message_and_names_the_task_in_a_trailer() {
    let named = scene("agent", "included", |_| "Parse".into());
    let squash = |scene: &Scene, written| scene.state.squash_message(scene.task(), BRANCH, written);
    let trailer = format!("Task: #{}", named.id());
    assert_eq!(
        squash(&named, Some("Parse durations\n")),
        format!("Parse durations\n\n{trailer}")
    );
    assert_eq!(
        squash(&named, Some("Parse durations\n\nFixes: 12")),
        format!("Parse durations\n\nFixes: 12\n{trailer}")
    );
    assert_eq!(
        squash(&named, Some("fix: durations")),
        format!("fix: durations\n\n{trailer}")
    );
    assert_eq!(
        squash(&named, None),
        format!("Merge #{}: Parse", named.id())
    );

    let unnamed = scene("agent", "omitted", |_| "Parse".into());
    assert_eq!(squash(&unnamed, Some("Parse durations")), "Parse durations");
    assert_eq!(squash(&unnamed, None), "Merge: Parse");
    // Submitted before the policy left tasks out.
    assert_eq!(
        squash(
            &unnamed,
            Some(&format!("Parse\n\nThe rest of #{}.", unnamed.id()))
        ),
        "Parse\n\nThe rest of."
    );
}

#[test]
fn the_message_of_a_submission_is_that_of_the_session_that_submitted_last() {
    let mut scene = scene("agent", "included", |_| "Parse".into());
    let commit = |byte| CommitId::Git(GitOid::from_bytes([byte; 20]));
    let message = |text: &str| {
        EventBody::Commented(Commented {
            kind: CommentKind::CommitMessage,
            ..Commented::plain(scene.task.into(), text)
        })
    };
    let (first, second) = (message("first"), message("second"));
    let mut now_ms = 5_000;
    let mut submit = |scene: &mut Scene, session, body, byte| -> CommentId {
        let actor = scene.fixture.agent_actor("coder", session);
        now_ms += 10;
        let written = scene
            .fixture
            .author_as(&scene.state, 0, actor.clone(), now_ms, body);
        scene
            .state
            .receive(written.clone(), Trust::Untrusted)
            .unwrap();
        let end = scene.fixture.author_as(
            &scene.state,
            0,
            actor,
            now_ms + 1,
            submit_session(session, commit(byte)),
        );
        scene.state.receive(end, Trust::Untrusted).unwrap();
        written.id().into()
    };
    let session = scene.session;
    let written = submit(&mut scene, session, first, 1);
    assert_eq!(
        scene.state.commit_message_comment(scene.task),
        Some(written)
    );
    assert!(
        !scene.task().item().comments()[&written].is_open(),
        "a message holds nothing up"
    );

    let session = scene
        .fixture
        .apply(
            &mut scene.state,
            0,
            4_000,
            start_session("coder", scene.task),
        )
        .id()
        .into();

    let written = submit(&mut scene, session, second, 2);
    assert_eq!(
        scene.state.commit_message_comment(scene.task),
        Some(written)
    );
}
