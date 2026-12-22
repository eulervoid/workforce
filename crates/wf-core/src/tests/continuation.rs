use std::time::Duration;

use crate::continuation::{ContinueWithin, NextWork, PastConversation, RunsOn};
use crate::id::{SessionId, TaskId};
use crate::identity::AgentId;
use crate::item::TaskState;
use crate::session::{CommitId, EndReason};
use crate::state::State;
use crate::testing::*;

const HOUR: ContinueWithin = ContinueWithin::For(Duration::from_secs(60 * 60));
/// When the agent last sent something.
const SENT_MS: u64 = 10_000_000;

struct Scene {
    fixture: Fixture,
    state: State,
    clock: u64,
    task: TaskId,
}

impl Scene {
    fn new() -> Self {
        let fixture = Fixture::new(2);
        let mut state = fixture.state();
        fixture.apply(&mut state, 0, 2_000, define_agent("coder"));
        fixture.apply(&mut state, 0, 2_001, define_agent("other"));
        let task = fixture
            .apply(&mut state, 0, 2_002, create("work"))
            .id()
            .into();
        Self {
            fixture,
            state,
            clock: 3_000,
            task,
        }
    }

    /// The task open again after a work session of `agent` that ended for `reason`.
    fn after(agent: &str, reason: EndReason) -> (Self, SessionId) {
        let mut scene = Self::new();
        let session = scene.session(agent, reason);
        (scene, session)
    }

    fn apply(&mut self, body: crate::event::EventBody) -> crate::event::Event {
        self.clock += 1;
        self.fixture.apply(&mut self.state, 0, self.clock, body)
    }

    fn session(&mut self, agent: &str, reason: EndReason) -> SessionId {
        let session = self.apply(start_session(agent, self.task)).id().into();
        self.apply(moved(self.task, TaskState::Review));
        self.apply(if reason == EndReason::Submitted {
            submit_session(session, commit())
        } else {
            end_session(session, reason)
        });
        self.apply(moved(self.task, TaskState::Open));
        session
    }

    fn agent(&self, name: &str) -> AgentId {
        AgentId {
            principal: self.fixture.founder.key(),
            name: name.parse().unwrap(),
        }
    }

    /// Whose conversation work of `coder` on device `device` goes on in, `age_ms` after the agent
    /// last sent something in the previous one.
    fn continued(&self, device: usize, within: ContinueWithin, age_ms: u64) -> Option<SessionId> {
        self.continued_on(&runs_on("claude-code", None), device, within, age_ms)
    }

    fn continued_on(
        &self,
        now: &RunsOn,
        device: usize,
        within: ContinueWithin,
        age_ms: u64,
    ) -> Option<SessionId> {
        let next = NextWork {
            task: self.task,
            agent: &self.agent("coder"),
            device: self.fixture.devices[device].key(),
            runs_on: now,
        };
        self.state
            .conversation_to_continue(next, within, SENT_MS + age_ms, |_| {
                Some(PastConversation {
                    runs_on: runs_on("claude-code", None),
                    last_sent_ms: SENT_MS,
                })
            })
    }
}

fn commit() -> CommitId {
    CommitId::Git("00112233445566778899aabbccddeeff00112233".parse().unwrap())
}

fn runs_on(harness: &str, model: Option<&str>) -> RunsOn {
    RunsOn {
        harness: harness.parse().unwrap(),
        model: model.map(str::to_string),
    }
}

#[test]
fn work_that_came_back_continues_the_conversation_while_its_cache_is_warm() {
    let (scene, session) = Scene::after("coder", EndReason::Submitted);
    assert_eq!(scene.continued(0, HOUR, 0), Some(session));
    assert_eq!(scene.continued(0, HOUR, 3_600_000), Some(session));
    assert_eq!(scene.continued(0, HOUR, 3_600_001), None, "it is cold");
    assert_eq!(scene.continued(0, ContinueWithin::Never, 0), None);
}

#[test]
fn only_the_same_agent_on_the_same_device_harness_and_model_continues() {
    let (scene, session) = Scene::after("coder", EndReason::Submitted);
    let on = |now| scene.continued_on(&now, 0, HOUR, 0);
    assert_eq!(on(runs_on("claude-code", None)), Some(session));
    assert_eq!(on(runs_on("codex", None)), None);
    assert_eq!(on(runs_on("claude-code", Some("opus"))), None);
    assert_eq!(scene.continued(1, HOUR, 0), None, "another device");
    let (scene, _) = Scene::after("other", EndReason::Submitted);
    assert_eq!(scene.continued(0, HOUR, 0), None, "another agent");
}

#[test]
fn only_the_latest_work_session_is_continued_and_only_if_it_submitted() {
    for reason in [
        EndReason::Released,
        EndReason::Failed,
        EndReason::TimedOut,
        EndReason::Cancelled,
    ] {
        let (scene, _) = Scene::after("coder", reason);
        assert_eq!(scene.continued(0, HOUR, 0), None, "{reason:?}");
    }
    let (mut scene, _) = Scene::after("coder", EndReason::Submitted);
    scene.session("coder", EndReason::Released);
    assert_eq!(scene.continued(0, HOUR, 0), None, "a later one was stuck");
    let latest = scene.session("coder", EndReason::Submitted);
    assert_eq!(scene.continued(0, HOUR, 0), Some(latest));
}

#[test]
fn work_that_did_not_come_back_and_a_first_session_start_a_new_conversation() {
    let mut scene = Scene::new();
    assert_eq!(scene.continued(0, HOUR, 0), None, "nothing came before");
    scene.session("coder", EndReason::Submitted);
    scene.apply(moved(scene.task, TaskState::Review));
    assert_eq!(scene.continued(0, HOUR, 0), None, "it is still in review");
}

#[test]
fn how_long_to_continue_is_a_duration_or_never() {
    let parsed = |text: &str| ContinueWithin::try_from(text.to_string());
    assert_eq!(parsed("never"), Ok(ContinueWithin::Never));
    assert_eq!(
        parsed("55m"),
        Ok(ContinueWithin::For(Duration::from_secs(55 * 60)))
    );
    assert!(parsed("always").unwrap_err().contains("`always`"));
}
