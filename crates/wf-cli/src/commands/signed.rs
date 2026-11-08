//! Writing what an owner signs for the event that carries it: the policy and the name of the
//! workforce.

use wf_core::event::{Event, EventBody};
use wf_core::hlc::Hlc;
use wf_core::id::WorkforceId;
use wf_core::state::State;

use crate::workspace::Workspace;

/// How often a statement is signed before a refusal stands, while events keep landing.
const SIGNING_ATTEMPTS: usize = 5;

/// Where a signed statement is authored. The state is read before the event is written, and the
/// daemon may take other events in between.
pub(super) trait Authoring {
    fn state(&self) -> &State;
    fn author(&mut self, body: EventBody) -> anyhow::Result<Event>;
    fn refresh(&mut self) -> anyhow::Result<()>;
}

impl Authoring for Workspace {
    fn state(&self) -> &State {
        Workspace::state(self)
    }

    fn author(&mut self, body: EventBody) -> anyhow::Result<Event> {
        Workspace::author(self, body)
    }

    fn refresh(&mut self) -> anyhow::Result<()> {
        Workspace::refresh(self)
    }
}

/// Signs, with `sign`, a statement for the workforce and the hlc of the next event, and authors
/// it. The signature binds the statement to the event that carries it, so that it cannot roll
/// the policy or the name back; an event that landed after the state was read takes that hlc
/// away, and the statement is signed again.
pub(super) fn author_signed(
    authoring: &mut impl Authoring,
    sign: impl Fn(WorkforceId, Hlc) -> anyhow::Result<EventBody>,
) -> anyhow::Result<Event> {
    let mut attempt = 1;
    loop {
        let state = authoring.state();
        let read = state.heads().clone();
        let workforce = state.workforce_id().expect("a workforce has an id");
        let hlc = state.next_hlc(wf_store::now_ms())?;
        let error = match authoring.author(sign(workforce, hlc)?) {
            Ok(event) => return Ok(event),
            Err(error) => error,
        };
        // Whatever the refusal, it was judged against events the signature did not see.
        authoring.refresh()?;
        if attempt == SIGNING_ATTEMPTS || authoring.state().heads() == &read {
            return Err(error);
        }
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use wf_core::event::PolicySet;
    use wf_core::identity::{PrincipalSigner, Signed};
    use wf_core::state::Trust;
    use wf_core::testing::{Fixture, create};

    use super::*;

    /// A daemon whose state the CLI read before `interlopers` more events landed, one before each
    /// event the CLI authors.
    struct Lagging {
        fixture: Fixture,
        read: State,
        latest: State,
        interlopers: usize,
    }

    impl Lagging {
        fn new(interlopers: usize) -> Self {
            let fixture = Fixture::new(2);
            let state = fixture.state();
            Self {
                fixture,
                read: state.clone(),
                latest: state,
                interlopers,
            }
        }
    }

    impl Authoring for Lagging {
        fn state(&self) -> &State {
            &self.read
        }

        fn author(&mut self, body: EventBody) -> anyhow::Result<Event> {
            let now_ms = wf_store::now_ms();
            if self.interlopers > 0 {
                self.interlopers -= 1;
                let landed = create("task", "landed in between");
                self.fixture
                    .apply(&mut self.latest, 1, now_ms + 1_000, landed);
            }
            let hlc = body
                .signed_hlc()
                .expect("only signed statements are authored here");
            let device = &self.fixture.devices[0];
            let event = self
                .latest
                .builder(device.key(), self.fixture.founder_actor(), now_ms)?
                .with_hlc(hlc)
                .sign(device, body)?;
            self.latest.receive(event.clone(), Trust::Untrusted)?;
            Ok(event)
        }

        fn refresh(&mut self) -> anyhow::Result<()> {
            self.read = self.latest.clone();
            Ok(())
        }
    }

    fn sign_policy(
        founder: &PrincipalSigner,
    ) -> impl Fn(WorkforceId, Hlc) -> anyhow::Result<EventBody> + '_ {
        move |workforce, hlc| {
            let policy = wf_core::policy::DEFAULT_POLICY_TOML.to_string();
            Ok(EventBody::PolicySet(Signed::sign(
                founder,
                Some(workforce),
                PolicySet { policy, hlc },
            )?))
        }
    }

    #[test]
    fn a_policy_is_signed_again_when_an_event_landed_after_the_state_was_read() {
        let mut lagging = Lagging::new(2);
        let founder = lagging.fixture.founder.clone();
        let event = author_signed(&mut lagging, sign_policy(&founder)).unwrap();
        assert!(lagging.latest.heads().contains(&event.id()));
        assert_eq!(lagging.interlopers, 0);
    }

    #[test]
    fn the_refusal_stands_when_events_keep_landing() {
        let mut lagging = Lagging::new(SIGNING_ATTEMPTS);
        let founder = lagging.fixture.founder.clone();
        let error = author_signed(&mut lagging, sign_policy(&founder)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<wf_core::validate::Invalid>(),
            Some(&wf_core::validate::Invalid::HlcNotAfterParents)
        );
    }
}
