//! The inbox per principal: with the founder `@ada` and the member `@grace`, each sees what waits
//! on them.

use crate::event::{Event, EventBody};
use crate::id::{CommentId, SessionId, TaskId};
use crate::identity::PrincipalKey;
use crate::inbox::{InboxKind, Waiting};
use crate::session::EndReason;
use crate::state::{State, Trust};
use crate::testing::*;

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
fn a_mention_on_a_bundle_waits_until_the_principal_acts_on_the_bundle() {
    let mut scene = Scene::new();
    let bundle: crate::id::BundleId = scene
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
