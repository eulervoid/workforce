//! The inbox per principal: with the founder `@ada` and the member `@grace`, each sees what waits
//! on them.

use crate::event::{BundleChange, Change, Event, EventBody};
use crate::graph::Readiness;
use crate::id::{BundleId, CommentId, HashId, ItemId, SessionId, TaskId};
use crate::identity::{Actor, PrincipalKey};
use crate::inbox::{InboxKind, Unread, Waiting};
use crate::item::TaskEntry;
use crate::session::{EndReason, SessionRole};
use crate::state::{State, Trust};
use crate::testing::*;
use crate::validate::{Invalid, PolicyViolation};

struct Scene {
    fixture: Fixture,
    state: State,
    clock: u64,
}

impl Scene {
    fn new() -> Self {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        Self {
            fixture,
            state,
            clock: 3_000,
        }
    }

    fn ada(&self) -> PrincipalKey {
        self.fixture.founder.key()
    }

    fn grace(&self) -> PrincipalKey {
        self.fixture.member.key()
    }

    fn by_ada(&mut self, body: EventBody) -> Event {
        self.clock += 1;
        self.fixture.apply(&mut self.state, 0, self.clock, body)
    }

    fn by_grace(&mut self, body: EventBody) -> Event {
        self.clock += 1;
        self.fixture
            .apply_as_member(&mut self.state, self.clock, body)
    }

    /// `@ada`'s agent `coder`, in `session`.
    fn by_agent(&mut self, session: SessionId, body: EventBody) -> Event {
        self.clock += 1;
        let actor = self.fixture.agent_actor("coder", session);
        let written = self
            .fixture
            .author_as(&self.state, 0, actor, self.clock, body);
        self.state
            .receive(written.clone(), Trust::Untrusted)
            .unwrap();
        written
    }

    fn item(&mut self, body: EventBody) -> TaskId {
        self.by_ada(body).id().into()
    }

    fn start(&mut self, item: TaskId) -> SessionId {
        self.by_ada(start_session("coder", item)).id().into()
    }

    fn waiting(&self, principal: PrincipalKey) -> Vec<(TaskId, Waiting)> {
        self.state
            .inbox(principal)
            .into_iter()
            .map(|entry| (self.state.task_id(entry.item).unwrap(), entry.waiting))
            .collect()
    }

    /// What waits on `principal`, on tasks and bundles.
    fn waiting_items(&self, principal: PrincipalKey) -> Vec<(ItemId, Waiting)> {
        self.state
            .inbox(principal)
            .into_iter()
            .map(|entry| (entry.item, entry.waiting))
            .collect()
    }

    /// A draft bundle that `@ada`'s agent creates.
    fn bundle_by_agent(&mut self, session: SessionId) -> BundleId {
        self.by_agent(session, create_bundle("plan", BundleState::Draft))
            .id()
            .into()
    }

    fn mentions(&self, principal: PrincipalKey) -> Vec<CommentId> {
        self.waiting(principal)
            .into_iter()
            .filter_map(|(_, waiting)| match waiting {
                Waiting::Mention { comment } => Some(comment),
                Waiting::Blocker { .. }
                | Waiting::PrincipalReview { .. }
                | Waiting::Recovery { .. }
                | Waiting::Draft => None,
            })
            .collect()
    }
}

#[test]
fn a_review_and_a_recovery_for_the_principal_wait_on_every_member() {
    let mut scene = Scene::new();
    let reviewed = scene.item(create_reviewed("check the parser", "manual"));
    let session = scene.start(reviewed);
    scene.by_ada(moved(reviewed, TaskState::Review));
    scene.by_ada(end_session(session, EndReason::Submitted));

    let failing = scene.item(create("flaky"));
    for _ in 0..3 {
        let session = scene.start(failing);
        scene.by_ada(end_session(session, EndReason::Released));
    }

    let kinds: Vec<_> = scene
        .waiting(scene.ada())
        .into_iter()
        .map(|(item, waiting)| (item, waiting.kind()))
        .collect();
    for expected in [
        (reviewed, InboxKind::PrincipalReview),
        (failing, InboxKind::Recovery),
    ] {
        assert!(kinds.contains(&expected), "{expected:?} in {kinds:?}");
    }
    assert_eq!(scene.waiting(scene.grace()), scene.waiting(scene.ada()));
}

#[test]
fn a_blocker_waits_on_the_principal_it_waits_on() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let to_grace: CommentId = scene
        .by_agent(session, blocker(task, "@grace which crate?"))
        .id()
        .into();
    let to_ada: CommentId = scene
        .by_agent(session, blocker(task, "which version?"))
        .id()
        .into();

    assert_eq!(
        scene.waiting(scene.grace()),
        [(task, Waiting::Blocker { comment: to_grace })]
    );
    assert_eq!(
        scene.waiting(scene.ada()),
        [(task, Waiting::Blocker { comment: to_ada })],
        "a blocker that names no one waits on the agent's principal"
    );
}

#[test]
fn a_mention_waits_on_the_principal_it_mentions_until_they_act_on_the_item() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let from_agent: CommentId = scene
        .by_agent(session, comment(task, "@grace FYI the API changed"))
        .id()
        .into();
    let from_ada: CommentId = scene
        .by_ada(comment(task, "@grace can you look?"))
        .id()
        .into();
    assert_eq!(scene.mentions(scene.grace()), [from_agent, from_ada]);
    assert!(scene.mentions(scene.ada()).is_empty());

    scene.by_ada(comment(task, "Thanks"));
    scene.by_ada(mentions_read(task, from_ada));
    assert_eq!(
        scene.mentions(scene.grace()),
        [from_agent, from_ada],
        "what @ada does on the item takes nothing out of @grace's inbox"
    );

    scene.by_grace(mentions_read(task, from_agent));
    assert_eq!(scene.mentions(scene.grace()), [from_ada]);
    scene.by_grace(comment(task, "on it"));
    assert!(scene.mentions(scene.grace()).is_empty());
}

#[test]
fn a_draft_waits_on_the_principal_of_the_agent_that_created_it() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let draft: TaskId = scene
        .by_agent(session, create_in("found on the way", TaskState::Draft))
        .id()
        .into();

    assert_eq!(scene.waiting(scene.ada()), [(draft, Waiting::Draft)]);
    assert!(scene.waiting(scene.grace()).is_empty());
}

#[test]
fn a_draft_marked_read_leaves_the_inbox_for_good_and_stays_a_draft() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let draft: TaskId = scene
        .by_agent(session, create_in("found on the way", TaskState::Draft))
        .id()
        .into();
    let item = |scene: &Scene| scene.state.item(draft.into()).unwrap().clone();
    let before = item(&scene);

    scene.by_grace(draft_read(draft));
    assert_eq!(
        scene.waiting(scene.ada()),
        [(draft, Waiting::Draft)],
        "a mark counts only for the principal who wrote it"
    );

    scene.by_ada(draft_read(draft));
    assert!(scene.waiting(scene.ada()).is_empty());
    let after = item(&scene);
    assert_eq!(after.updated(), before.updated(), "reading is not a change");
    assert_eq!(
        after.principal_touched(),
        None,
        "reading is not acting on the task: no recovery level starts again"
    );
    let Some(TaskEntry::Live(live)) = scene.state.task(draft) else {
        panic!("the draft is live")
    };
    assert_eq!(live.state(), TaskState::Draft);

    scene.by_agent(session, edit(draft, Change::Title("clearer".into())));
    scene.by_agent(session, comment(draft, "seen again"));
    assert!(
        scene.waiting(scene.ada()).is_empty(),
        "what an agent does to it does not bring it back"
    );
    let mention: CommentId = scene
        .by_agent(session, comment(draft, "@ada is this still so?"))
        .id()
        .into();
    assert_eq!(
        scene.waiting(scene.ada()),
        [(draft, Waiting::Mention { comment: mention })]
    );
}

#[test]
fn what_can_be_marked_read_on_an_item_is_its_draft_and_its_mentions() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let draft: TaskId = scene
        .by_agent(session, create_in("found on the way", TaskState::Draft))
        .id()
        .into();
    let unread = |scene: &Scene, item: TaskId| scene.state.unread(item.into(), scene.ada());
    assert_eq!(unread(&scene, task), None);
    assert_eq!(unread(&scene, draft), Some(Unread::Draft));

    let mention = |scene: &mut Scene, item: TaskId| -> CommentId {
        scene
            .by_agent(session, comment(item, "@ada look"))
            .id()
            .into()
    };
    let up_to = mention(&mut scene, task);
    assert_eq!(unread(&scene, task), Some(Unread::Mentions { up_to }));
    mention(&mut scene, draft);
    let up_to = mention(&mut scene, draft);
    let both = unread(&scene, draft).unwrap();
    assert_eq!(both, Unread::DraftAndMentions { up_to });
    for mark in both.marks(draft.into()) {
        scene.by_ada(mark);
    }
    assert_eq!(unread(&scene, draft), None);
}

#[test]
fn a_draft_is_marked_read_only_by_a_principal_who_has_seen_it() {
    let fixture = Fixture::new(2);
    let mut state = fixture.state();
    let mut other = fixture.state();
    fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
    let task: TaskId = fixture
        .apply(&mut state, 0, 2_001, create("work"))
        .id()
        .into();
    let session = SessionId::from(
        fixture
            .apply(&mut state, 0, 2_002, start_session("coder", task))
            .id(),
    );

    let agent = fixture.agent_actor("coder", session);
    let daemon = Actor::Daemon(fixture.founder.key());
    for actor in [agent.clone(), daemon] {
        let written = fixture.author_as(&state, 0, actor, 2_003, draft_read(task));
        assert_eq!(
            state.receive(written, Trust::Untrusted).map(|_| ()),
            Err(Invalid::DraftReadNotByPrincipal)
        );
    }
    assert_eq!(
        state.check_actor(fixture.devices[0].key(), &agent, &draft_read(task)),
        Err(PolicyViolation::AgentCannotWrite("DraftRead"))
    );

    // Device 1 writes without having seen the task.
    let unseen = fixture.author(&other, 1, 2_004, draft_read(task));
    assert_eq!(
        state.receive(unseen, Trust::Untrusted).map(|_| ()),
        Err(Invalid::ItemOutsideCausalPast(task.into()))
    );
    let ghost = TaskId::from(crate::id::EventId::of(b"ghost"));
    let unknown = fixture.author(&other, 1, 2_004, draft_read(ghost));
    assert_eq!(
        other.receive(unknown, Trust::Untrusted).map(|_| ()),
        Err(Invalid::ItemOutsideCausalPast(ghost.into()))
    );
}

#[test]
fn a_mention_on_a_bundle_waits_until_the_principal_acts_on_the_bundle() {
    let mut scene = Scene::new();
    let bundle: BundleId = scene
        .by_ada(create_bundle("plan", BundleState::Draft))
        .id()
        .into();
    let mention: CommentId = scene
        .by_ada(comment(bundle, "@grace does this plan hold?"))
        .id()
        .into();
    let on_bundle = |scene: &Scene| {
        scene
            .state
            .inbox(scene.grace())
            .into_iter()
            .filter(|entry| entry.item == bundle)
            .map(|entry| entry.waiting)
            .collect::<Vec<_>>()
    };
    assert_eq!(on_bundle(&scene), [Waiting::Mention { comment: mention }]);
    assert_eq!(scene.state.inbox_title(bundle.into()), "plan");
    scene.by_grace(bundle_moved(bundle, BundleState::Open));
    assert!(
        on_bundle(&scene).is_empty(),
        "moving the bundle is acting on it"
    );
}

#[test]
fn a_draft_bundle_waits_on_the_principal_of_the_agent_that_created_it_until_they_act_on_it() {
    let acts: [fn(BundleId) -> EventBody; 4] = [
        |bundle| bundle_moved(bundle, BundleState::Open),
        |bundle| bundle_moved(bundle, BundleState::Cancelled),
        |bundle| edit_bundle(bundle, BundleChange::Title("clearer".into())),
        |bundle| comment(bundle, "split it further"),
    ];
    for act in acts {
        let mut scene = Scene::new();
        let task = scene.item(create("work"));
        let session = scene.start(task);
        let bundle = scene.bundle_by_agent(session);
        scene.by_ada(create_bundle("her own plan", BundleState::Draft));

        let drafts = [(ItemId::from(bundle), Waiting::Draft)];
        assert_eq!(
            scene.waiting_items(scene.ada()),
            drafts,
            "a principal's own draft bundle does not wait"
        );
        assert!(scene.waiting_items(scene.grace()).is_empty());
        let what = scene.state.what_waits(&scene.state.inbox(scene.ada())[0]);
        for command in ["wf bundle open", "wf bundle cancel", "wf inbox read"] {
            let command = format!("`{command} {}`", bundle.short());
            assert!(what.contains(&command), "{command} in {what}");
        }
        assert!(what.starts_with("drafted by @"), "{what}");

        scene.by_agent(session, comment(bundle, "one more thought"));
        assert_eq!(scene.waiting_items(scene.ada()), drafts);
        scene.by_ada(act(bundle));
        assert!(scene.waiting_items(scene.ada()).is_empty());
    }
}

#[test]
fn a_draft_bundle_marked_read_leaves_the_inbox_and_stays_a_draft() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let bundle = scene.bundle_by_agent(session);
    let unread = |scene: &Scene| scene.state.unread(bundle.into(), scene.ada());
    assert_eq!(unread(&scene), Some(Unread::Draft));
    scene.by_ada(draft_read(bundle));
    assert_eq!(unread(&scene), None);
    assert!(scene.waiting_items(scene.ada()).is_empty());
    assert_eq!(
        scene.state.bundle(bundle).unwrap().state(),
        BundleState::Draft
    );
}

#[test]
fn draft_tasks_in_an_agents_draft_bundle_wait_as_the_bundle_until_it_leaves_draft() {
    for released in [BundleState::Open, BundleState::Cancelled] {
        let mut scene = Scene::new();
        let task = scene.item(create("work"));
        let session = scene.start(task);
        let bundle = scene.bundle_by_agent(session);
        let draft: TaskId = scene
            .by_agent(session, create_in("first part", TaskState::Draft))
            .id()
            .into();
        scene.by_agent(session, put_in_bundle(draft, Some(bundle)));

        assert_eq!(
            scene.waiting_items(scene.ada()),
            [(bundle.into(), Waiting::Draft)],
            "one entry for the bundle and what it holds"
        );
        assert_eq!(scene.state.unread(draft.into(), scene.ada()), None);
        scene.by_ada(draft_read(bundle));
        assert!(
            scene.waiting_items(scene.ada()).is_empty(),
            "reading the bundle does not bring up each of its tasks"
        );
        scene.by_ada(bundle_moved(bundle, released));
        assert_eq!(
            scene.waiting_items(scene.ada()),
            [(draft.into(), Waiting::Draft)],
            "once the bundle is {released}, its drafts wait by themselves"
        );
    }
}

#[test]
fn a_draft_task_waits_by_itself_when_its_draft_bundle_does_not_wait_on_the_same_principal() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let bundles: [BundleId; 2] = [
        scene
            .by_ada(create_bundle("her own plan", BundleState::Draft))
            .id()
            .into(),
        scene
            .by_grace(create_bundle("a member's plan", BundleState::Draft))
            .id()
            .into(),
    ];
    let draft: TaskId = scene
        .by_agent(session, create_in("found on the way", TaskState::Draft))
        .id()
        .into();
    for bundle in bundles {
        scene.by_agent(session, put_in_bundle(draft, Some(bundle)));
        assert_eq!(
            scene.waiting_items(scene.ada()),
            [(draft.into(), Waiting::Draft)]
        );
    }
}

#[test]
fn a_line_of_the_inbox_says_by_itself_what_waits_and_what_to_do() {
    let mut scene = Scene::new();
    let task = scene.item(create("work"));
    let session = scene.start(task);
    let asked = scene.by_agent(session, blocker(task, "Which one?"));
    let item = task.short();
    let line = |scene: &Scene, waiting: Waiting| {
        scene.state.what_waits(&crate::inbox::InboxEntry {
            item: task.into(),
            waiting,
        })
    };
    let asked = CommentId::from(asked.id());
    assert_eq!(
        line(&scene, Waiting::Blocker { comment: asked }),
        format!(
            "blocker {0}: answer with `wf comment {item} \"...\" --resolve {0}`",
            asked.short()
        )
    );
    let review = |commit| Waiting::PrincipalReview {
        commit,
        stale: None,
        reason: crate::inbox::PrincipalReviewReason::Step,
    };
    assert_eq!(
        line(&scene, review(None)),
        "review of work without commits: read it, then `wf review`"
    );
    let failed = Waiting::Recovery {
        role: SessionRole::Work,
        failures: 2,
        last: session,
    };
    assert_eq!(
        line(&scene, failed),
        format!(
            "2 sessions did not finish (last: the last one ended); comment with what to do differently, or `wf session start {item}`"
        )
    );
}

#[test]
fn a_blocker_on_a_finished_task_waits_on_no_one_until_the_task_is_opened_again() {
    for finished in [TaskState::Done, TaskState::Cancelled] {
        let mut scene = Scene::new();
        let task = scene.item(create("work"));
        let question = CommentId::from(scene.by_ada(blocker(task, "which crate?")).id());
        let waits = [(task, Waiting::Blocker { comment: question })];
        assert_eq!(scene.waiting(scene.ada()), waits);

        scene.by_ada(moved(task, finished));
        assert_eq!(scene.waiting(scene.ada()), [], "{finished}");

        scene.by_ada(moved(task, TaskState::Open));
        assert_eq!(scene.waiting(scene.ada()), waits, "{finished}");
        let Some(TaskEntry::Live(live)) = scene.state.task(task) else {
            panic!("the task is live");
        };
        assert_eq!(
            scene.state.readiness(&scene.state.dependency_graph(), live),
            Some(Readiness::Blocked),
            "{finished}"
        );
    }
}
