//! What the policy leaves out of the history: the commits of a submission it refuses, and the
//! messages of what lands.

use crate::event::{CommentKind, Commented, EventBody};
use crate::history::{WrittenCommit, unnamed_branch};
use crate::id::{CommentId, HashId, SessionId, TaskId};
use crate::item::Task;
use crate::session::{CommitId, GitOid, Verdict};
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
    landing_scene("merge", attribution, task_reference, title)
}

/// The same for work that lands as `landing` says.
fn landing_scene(
    landing: &str,
    attribution: &str,
    task_reference: &str,
    title: impl FnOnce(&str) -> String,
) -> Scene {
    let fixture = Fixture::new(1);
    let mut state = fixture.state();
    let source = crate::policy::DEFAULT_POLICY_TOML.replace(
        "[merge]\n",
        &format!(
            "[commits]\nattribution = \"{attribution}\"\n\n\
             [merge]\nlanding = \"{landing}\"\ntask_reference = \"{task_reference}\"\n"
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
            .refused_commits(self.task, &[by("Ada", message)], BRANCH)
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
            .refused_commits(scene.task, &[by("@ada/coder", &message)], BRANCH),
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
    let refused = scene.state.refused_commits(
        scene.task,
        &[by("Ada", "one"), by("@ada/coder", "two\n\nmore")],
        BRANCH,
    );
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

#[test]
fn a_branch_that_does_not_name_its_task_has_the_words_of_the_title_it_was_created_with() {
    let task = |byte| TaskId::from_bytes([byte; 32]);
    let words = |title: &str| {
        let name = unnamed_branch(task(1), title);
        let (words, suffix) = name.rsplit_once('-').unwrap();
        assert_eq!(suffix.len(), 6, "{name}");
        assert!(!name.contains(&HashId::short(&task(1))), "{name}");
        words.to_string()
    };
    assert_eq!(words("Parse durations: `1h 30m`"), "parse-durations-1h-30m");
    assert_eq!(
        words("wf blame, after #k3f7ab/c7f2 and @ada/coder: Größe"),
        "blame-after-and-grosse"
    );
    assert_eq!(words("#k3f7ab"), "change");
    assert_eq!(words("wf"), "change");
    let long = words(&"several words ".repeat(20));
    assert!(long.len() <= 50, "{long}");
    assert!(
        long.split('-')
            .all(|word| ["several", "words"].contains(&word)),
        "only whole words: {long}"
    );

    assert_eq!(
        unnamed_branch(task(1), "Parse"),
        unnamed_branch(task(1), "Parse")
    );
    assert_ne!(
        unnamed_branch(task(1), "Parse"),
        unnamed_branch(task(2), "Parse"),
        "two tasks with the same title"
    );
}

/// The title and body of the pull request of the task of `scene` once `@ada/coder` and the
/// founder approved it.
fn pull_request(scene: &mut Scene, written: Option<&str>) -> (String, String) {
    let reviewed = CommitId::Git(GitOid::from_bytes([7; 20]));
    let end = submit_session(scene.session, reviewed);
    scene.fixture.apply(&mut scene.state, 0, 2_000, end);
    let session: SessionId = scene
        .fixture
        .apply(
            &mut scene.state,
            0,
            2_100,
            start_review("coder", scene.task, reviewed),
        )
        .id()
        .into();
    let agent = scene.fixture.agent_actor("coder", session);
    for (at, by) in [(2_200, agent), (2_300, scene.fixture.founder_actor())] {
        let approved = verdict(scene.task, reviewed, Verdict::Approve);
        let written = scene.fixture.author_as(&scene.state, 0, by, at, approved);
        scene.state.receive(written, Trust::Untrusted).unwrap();
    }
    let text = scene
        .state
        .pull_request_text(scene.task(), reviewed, BRANCH, written);
    (text.title, text.body)
}

#[test]
fn a_pull_request_names_its_task_and_who_approved_it_unless_the_history_does_not() {
    let title = |_: &str| "Units, as @ada/coder said".to_string();
    let mut named = scene("agent", "included", title);
    let (heading, body) = pull_request(&mut named, None);
    assert_eq!(
        heading,
        format!("#{}: Units, as @ada/coder said", named.id())
    );
    assert!(body.contains("approved in wf by @ada"), "{body}");
    assert!(body.contains("@ada/coder"), "{body}");

    let mut without_agents = scene("principal", "included", title);
    let (heading, body) = pull_request(&mut without_agents, None);
    assert_eq!(heading, format!("#{}: Units, as said", without_agents.id()));
    assert!(body.contains("approved in wf by @ada."), "{body}");
    assert!(!body.contains("coder"), "{body}");
}

#[test]
fn a_pull_request_that_does_not_name_its_task_says_what_the_agent_wrote_for_it() {
    let mut scene = scene("principal", "omitted", |other| format!("Units (#{other})"));
    let written = "Parse units\n\nOne was not enough.\n\n- `1h`\n";
    let (title, body) = pull_request(&mut scene, Some(written));
    assert_eq!(
        (title.as_str(), body.as_str()),
        ("Parse units", "One was not enough.\n\n- `1h`")
    );
    let reviewed = CommitId::Git(GitOid::from_bytes([7; 20]));
    let text = |written| {
        let text = scene
            .state
            .pull_request_text(scene.task(), reviewed, BRANCH, written);
        (text.title, text.body)
    };
    // Submitted before the policy left tasks out.
    assert_eq!(text(None), ("Units".to_string(), String::new()));
}

/// Which of `message`s lack the trailer the policy asks for.
fn without_trailer<'message>(scene: &Scene, messages: &[&'message str]) -> Vec<&'message str> {
    messages
        .iter()
        .copied()
        .filter(|message| {
            let refused = scene
                .state
                .refused_commits(scene.task, &[by("Ada", message)], BRANCH);
            let trailer = format!("Task: #{}", scene.id());
            refused.iter().for_each(|commit| {
                assert_eq!(commit.missing_trailer.as_ref(), Some(&trailer));
                assert!(commit.in_message.is_empty() && !commit.by_agent);
            });
            !refused.is_empty()
        })
        .collect()
}

#[test]
fn commits_that_land_as_they_are_are_refused_without_the_trailer_of_their_task() {
    let scene = landing_scene("commits", "principal", "trailer", |_| "Parse".into());
    let trailer = format!("Task: #{}", scene.id());
    let with = [
        format!("Parse\n\n{trailer}"),
        format!("Parse #{}\n\nWhy.\n\n{trailer}", scene.id()),
        format!("Parse\n\nFixes: 12\n  and 13\n{trailer}"),
        format!("Parse\n\n{trailer}\nFixes: 12"),
        // Where git adds it to what it wrote itself.
        format!("Parse\n\nas before\nSigned-off-by: Ada <a@example.com>\n{trailer}"),
        format!("Parse\n\nas before\n(cherry picked from commit 12)\n{trailer}"),
    ];
    let with: Vec<&str> = with.iter().map(String::as_str).collect();
    assert_eq!(without_trailer(&scene, &with), Vec::<&str>::new());

    let without = [
        "Parse".to_string(),
        trailer.clone(),
        format!("Parse\n{trailer}"),
        format!("Parse\n\nWhy.\n{trailer}"),
        format!("Parse\n\nhttps://example.com\n{trailer}"),
        format!("Parse\n\n{trailer}\n\nWhy."),
        format!("Parse\n\n{trailer}xyz"),
        "Parse\n\nTask: #zzzzzz".to_string(),
    ];
    let without: Vec<&str> = without.iter().map(String::as_str).collect();
    assert_eq!(without_trailer(&scene, &without), without);
}

#[test]
fn an_agent_is_asked_for_the_trailer_only_where_its_commits_land_as_they_are() {
    for (landing, task_reference) in [
        ("merge", "trailer"),
        ("squash", "trailer"),
        ("commits", "included"),
        ("commits", "omitted"),
    ] {
        let scene = landing_scene(landing, "principal", task_reference, |_| "Parse".into());
        assert_eq!(without_trailer(&scene, &["Parse"]), Vec::<&str>::new());
    }
}

#[test]
fn a_trailer_names_the_task_of_a_merge_and_of_a_squashed_commit_once() {
    let scene = scene("principal", "trailer", |_| "Parse".into());
    let trailer = format!("Task: #{}", scene.id());
    let merge = scene.state.merge_message(scene.task(), BRANCH);
    assert_eq!(merge, format!("Merge: Parse\n\n{trailer}"));

    let squash = |written: Option<&str>| scene.state.squash_message(scene.task(), BRANCH, written);
    assert_eq!(squash(None), merge, "submitted without a message");
    for (written, separator) in [
        ("Parse durations", "\n\n"),
        ("fix: durations", "\n\n"),
        ("Parse\n\nSee\nFixes: 12", "\n\n"),
        ("Parse\n\nhttps://example.com", "\n\n"),
        ("Parse\n\nFixes: 12", "\n"),
        ("Parse\n\nFixes: 12\n  and 13", "\n"),
        (
            "Parse\n\nas before\nSigned-off-by: Ada <a@example.com>",
            "\n",
        ),
    ] {
        let named = format!("{written}{separator}{trailer}");
        assert_eq!(squash(Some(written)), named);
        assert_eq!(squash(Some(&named)), named, "it has the trailer");
    }
    let first = format!("Parse\n\n{trailer}\nFixes: 12");
    assert_eq!(squash(Some(&first)), first);
}

#[test]
fn a_pull_request_with_a_trailer_has_the_title_of_the_task_and_ends_in_the_trailer() {
    let title = |_: &str| "Units, as @ada/coder said".to_string();
    let mut named = scene("principal", "trailer", title);
    let (heading, body) = pull_request(&mut named, None);
    assert_eq!(heading, "Units, as said");
    let (before, last) = body.rsplit_once("\n\n").unwrap();
    assert_eq!(last, format!("Task: #{}", named.id()));

    let mut included = scene("principal", "included", title);
    assert_eq!(before, pull_request(&mut included, None).1);

    let mut without_a_title = scene("principal", "trailer", |_| "@ada/coder".into());
    assert_eq!(pull_request(&mut without_a_title, None).0, "Change");
}
