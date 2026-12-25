//! Permission requests that agents make and the principal answers.

use std::sync::Mutex;

use tokio::sync::oneshot;
use wf_core::id::{SessionId, WorkforceId};
use wf_harness::Permission;

use crate::proto::HeldPermission;

struct Request {
    workforce: WorkforceId,
    held: HeldPermission,
    reply: oneshot::Sender<Permission>,
}

/// Why a request was not answered.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum NotAnswered {
    #[error("that session is not waiting for an answer")]
    NoRequest,
    #[error(
        "the request that was answered does not wait any more, but another of that session does; look again"
    )]
    Another,
}

/// The requests that wait for the principal. Runtime state: a request does not outlive its session,
/// nor the daemon, and its agent is told no when it goes.
#[derive(Default)]
pub(crate) struct Held {
    requests: Mutex<Vec<Request>>,
}

impl Held {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Request>> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn hold(
        &self,
        workforce: WorkforceId,
        session: SessionId,
        what: &str,
        passed: Vec<String>,
    ) -> oneshot::Receiver<Permission> {
        let (reply, answer) = oneshot::channel();
        let mut requests = self.lock();
        // No two are held since the same time, so that it tells them apart.
        let since_ms = requests.last().map_or(0, |last| last.held.since_ms + 1);
        requests.push(Request {
            workforce,
            held: HeldPermission {
                session,
                what: what.to_string(),
                passed,
                since_ms: since_ms.max(wf_store::now_ms()),
            },
            reply,
        });
        answer
    }

    pub(crate) fn list(&self, workforce: WorkforceId) -> Vec<HeldPermission> {
        self.lock()
            .iter()
            .filter(|request| request.workforce == workforce)
            .map(|request| request.held.clone())
            .collect()
    }

    /// Answers the request of the session held since `since_ms`, which the principal saw. When that
    /// one is gone, another is left waiting: the principal has not read it.
    pub(crate) fn answer(
        &self,
        session: SessionId,
        since_ms: u64,
        answer: Permission,
    ) -> Result<HeldPermission, NotAnswered> {
        let mut requests = self.lock();
        let mut of_session = requests
            .iter()
            .enumerate()
            .filter(|(_, request)| request.held.session == session)
            .peekable();
        if of_session.peek().is_none() {
            return Err(NotAnswered::NoRequest);
        }
        let (index, _) = of_session
            .find(|(_, request)| request.held.since_ms == since_ms)
            .ok_or(NotAnswered::Another)?;
        let request = requests.remove(index);
        let _ = request.reply.send(answer);
        Ok(request.held)
    }

    /// Drops the requests of a session that is over. Their agents are gone with it.
    pub(crate) fn forget(&self, session: SessionId) {
        self.lock()
            .retain(|request| request.held.session != session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wf_core::id::EventId;

    fn held_by(held: &Held, session: SessionId) -> oneshot::Receiver<Permission> {
        held.hold(
            WorkforceId::from(EventId::of(b"workforce")),
            session,
            "rm -rf target",
            Vec::new(),
        )
    }

    #[test]
    fn only_the_request_the_principal_saw_is_answered() {
        let held = Held::default();
        let session = SessionId::from(EventId::of(b"session"));
        let mut first = held_by(&held, session);
        let seen = held.requests.lock().unwrap()[0].held.since_ms;

        // Another request arrives after the principal looked; the answer was for `seen`.
        let mut second = held_by(&held, session);
        let later = held.requests.lock().unwrap()[1].held.since_ms;
        assert_ne!(later, seen, "also when both came at once");
        assert!(held.answer(session, seen, Permission::Allow).is_ok());
        assert_eq!(first.try_recv().unwrap(), Permission::Allow);
        assert_eq!(
            held.answer(session, seen, Permission::Allow),
            Err(NotAnswered::Another)
        );
        assert!(second.try_recv().is_err(), "nothing was answered");

        // They are answered in any order.
        let _third = held_by(&held, session);
        let last = held.requests.lock().unwrap()[1].held.since_ms;
        assert!(held.answer(session, last, Permission::Deny).is_ok());
        assert!(held.answer(session, later, Permission::Deny).is_ok());
        assert_eq!(second.try_recv().unwrap(), Permission::Deny);

        let other = SessionId::from(EventId::of(b"other"));
        assert_eq!(
            held.answer(other, seen, Permission::Deny),
            Err(NotAnswered::NoRequest)
        );
    }
}
