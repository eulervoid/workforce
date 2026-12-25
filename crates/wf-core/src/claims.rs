//! Claims: what a session alone may work on. A session claims its task in its role: a work
//! session the task's work, a review session its step of the submitted commit, a supervise
//! session the task's open blockers, a diagnose session the task's diagnosis. Two sessions with
//! the same task and the same role (for a review: the same commit and step) claim the same thing,
//! and of their live claims the earliest by `(hlc, EventId)` holds it. Pure functions of the
//! state: nothing about a claim is stored.
//!
//! A claim lasts while its session is live, and a session is live until its `SessionEnded`. A
//! session that dies on a running device is ended by that device's daemon, so the only death the
//! others must notice is the device's: its lease, read from the [`Presence`] of devices. A daemon
//! of the principal takes over the claims of a gone device by ending its sessions `LeaseExpired`
//! ([`State::claimable`]).
//!
//! A merge is claimed apart from sessions, by a device with `MergeClaimed` on the reviewed commit
//! ([`State::merge_holder`]): it lasts as long as its device is there, and nothing ends it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::id::{HashId, SessionId, TaskId};
use crate::identity::DeviceKey;
use crate::item::MergeClaim;
use crate::policy::Policy;
use crate::remedy::Remedy;
use crate::session::{CommitId, EndReason, Session, SessionRole};
use crate::state::State;

/// A session cannot start on what a live session holds.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("#{} already has a live {} session, {holder}", .item.short(), .role.name())]
pub struct TaskClaimed {
    pub item: TaskId,
    pub role: SessionRole,
    /// The session that holds the task, as [`State::actor_label`] names it.
    pub holder: String,
}

impl TaskClaimed {
    pub fn remedy(&self) -> Remedy {
        Remedy::run("stop it first", "wf session stop")
    }
}

/// The longest a daemon goes between two notes that it listens ([`Listener::listen`]). A clock that
/// moved further than this, or back by more, jumped: the machine slept, or its clock was set.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// What one daemon hears of the other devices, and since when it has listened without a break. The
/// daemon keeps it while it runs and reads it as a [`Presence`], which says who is gone.
///
/// Every use says what the clock reads, and one that finds that it jumped has the daemon listen
/// only since then. So whatever runs first after a sleep finds it, before it judges who is gone.
#[derive(Clone, Debug)]
pub struct Listener {
    /// What was heard up to `listened_until_ms`.
    presence: Presence,
    /// Up to when the daemon is known to have listened, in milliseconds since the epoch.
    listened_until_ms: u64,
    /// How often its listening broke off so far.
    breaks: u64,
}

impl Listener {
    /// Of a daemon that starts to listen at `now_ms`.
    pub fn new(now_ms: u64) -> Self {
        Self {
            presence: Presence::new(now_ms, []),
            listened_until_ms: now_ms,
            breaks: 0,
        }
    }

    /// Notes that the daemon listens at `now_ms`; it does so more often than every
    /// `LONGEST_PAUSE`, or the time since the last note counts as a sleep.
    pub fn listen(&mut self, now_ms: u64) {
        let moved_ms = now_ms.abs_diff(self.listened_until_ms);
        if u128::from(moved_ms) > LONGEST_PAUSE.as_millis() {
            self.presence.listening_since_ms = now_ms;
            self.breaks += 1;
            // Of a clock that was set back, no device was heard from later than now.
            for heard_ms in self.presence.heard_ms.values_mut() {
                *heard_ms = now_ms.min(*heard_ms);
            }
        }
        self.listened_until_ms = now_ms;
    }

    /// Notes that `device` was heard from at `now_ms`.
    pub fn hear(&mut self, device: DeviceKey, now_ms: u64) {
        self.listen(now_ms);
        self.presence.heard_ms.insert(device, now_ms);
    }

    /// Notes that an event `device` wrote at `wrote_ms` by its own clock arrived at `now_ms`, from
    /// whichever device: it was there when it wrote it, if not later than now.
    pub fn hear_of(&mut self, device: DeviceKey, wrote_ms: u64, now_ms: u64) {
        self.listen(now_ms);
        let heard_ms = self.presence.heard_ms.entry(device).or_default();
        *heard_ms = (*heard_ms).max(wrote_ms.min(now_ms));
    }

    /// Which devices are there as far as the daemon knows at `now_ms`.
    pub fn presence(&mut self, now_ms: u64) -> Presence {
        self.listen(now_ms);
        self.presence.clone()
    }

    /// How often the listening of the daemon broke off up to `now_ms`, as over a sleep of its
    /// machine. When that grew, the others may have done things since that it has not heard of.
    pub fn breaks(&mut self, now_ms: u64) -> u64 {
        self.listen(now_ms);
        self.breaks
    }

    /// Has the daemon have listened since `by_ms` earlier, and heard what it heard that much
    /// earlier. For the tests, which cannot wait out a lease.
    #[doc(hidden)]
    pub fn backdate(&mut self, by_ms: u64) {
        let Presence {
            listening_since_ms,
            heard_ms,
        } = &mut self.presence;
        for at_ms in heard_ms.values_mut().chain([listening_since_ms]) {
            *at_ms = at_ms.saturating_sub(by_ms);
        }
    }

    /// Has the daemon have slept for `by_ms` until now, right after it last listened. For the
    /// tests, which cannot have the machine sleep.
    #[doc(hidden)]
    pub fn slept(&mut self, by_ms: u64) {
        self.backdate(by_ms);
        self.listened_until_ms = self.listened_until_ms.saturating_sub(by_ms);
    }
}

/// What one daemon knows at one moment of which devices are still there: when it last heard from
/// each and since when it has listened without a break: since it started, or since the clock last
/// jumped, as over a sleep ([`Listener`]). A device not heard from for the policy's `[claims] lease`
/// is gone, counted by this daemon's clock and only once the daemon has listened that long, since
/// before that it could not have heard from anyone.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Presence {
    /// Since when the daemon has listened without a break, in milliseconds since the epoch.
    listening_since_ms: u64,
    /// When each device was last heard from, in milliseconds since the epoch.
    heard_ms: BTreeMap<DeviceKey, u64>,
}

impl Presence {
    pub fn new(
        listening_since_ms: u64,
        heard_ms: impl IntoIterator<Item = (DeviceKey, u64)>,
    ) -> Self {
        Self {
            listening_since_ms,
            heard_ms: heard_ms.into_iter().collect(),
        }
    }

    /// When each device was last heard from, in milliseconds since the epoch.
    pub fn heard_ms(&self) -> impl Iterator<Item = (DeviceKey, u64)> + '_ {
        self.heard_ms.iter().map(|(device, at)| (*device, *at))
    }

    /// Whether this daemon has heard from `device` since it listens: before that, nothing `device`
    /// wrote, a claim among it, could have reached it.
    pub fn heard(&self, device: DeviceKey) -> bool {
        self.heard_ms
            .get(&device)
            .is_some_and(|at_ms| *at_ms >= self.listening_since_ms)
    }

    /// Since when `device` has been silent as far as this daemon knows: since it was last heard
    /// from, or since the daemon listens when it was not heard from since.
    pub fn silent_since_ms(&self, device: DeviceKey) -> u64 {
        let heard = self.heard_ms.get(&device).copied().unwrap_or_default();
        heard.max(self.listening_since_ms)
    }

    /// Whether `device` has been silent for longer than `lease` at `now_ms`.
    pub fn gone(&self, device: DeviceKey, lease: Duration, now_ms: u64) -> bool {
        u128::from(now_ms.saturating_sub(self.silent_since_ms(device))) > lease.as_millis()
    }
}

impl State {
    /// The session that holds the claim on `task` in `role`: of the live sessions that claim it,
    /// the earliest by `(hlc, EventId)`. The others have lost it and are meant to end
    /// `Outclaimed` ([`State::outclaimed`]).
    pub fn holder(&self, item: TaskId, role: &SessionRole) -> Option<&Session> {
        self.sessions_of(item)
            .filter(|session| session.is_live() && session.role == *role)
            .min_by_key(|session| session.started())
    }

    /// Refuses a session on `task` in `role` while a live one holds it.
    pub fn ensure_unclaimed(&self, item: TaskId, role: &SessionRole) -> Result<(), TaskClaimed> {
        match self.holder(item, role) {
            Some(holder) => Err(TaskClaimed {
                item,
                role: role.clone(),
                holder: self.actor_label(&holder.actor()),
            }),
            None => Ok(()),
        }
    }

    /// The live sessions on `device` whose claim an earlier session holds, such as after two
    /// devices claimed the same task while they could not reach each other. Its daemon ends them
    /// `Outclaimed`.
    pub fn outclaimed(&self, device: DeviceKey) -> Vec<SessionId> {
        self.live_sessions()
            .filter(|session| session.device() == device)
            .filter(|session| {
                self.holder(session.task(), &session.role)
                    .is_some_and(|holder| holder.id() != session.id())
            })
            .map(Session::id)
            .collect()
    }

    /// For a session that lost its claim, the session that has it instead. For one ended
    /// `LeaseExpired`, the first of the same task and role that started after the end: the
    /// takeover's. For one ended `Outclaimed`, the earliest of them that started before it and had
    /// not ended by then: the holder. `None` for a live session, for the other ends, and while the
    /// session that has it has not arrived.
    pub fn taken_over_by(&self, session: &Session) -> Option<&Session> {
        let ended = session.ended()?;
        let rivals = self
            .sessions_of(session.task())
            .filter(|other| other.role == session.role && other.id() != session.id());
        match ended.reason {
            EndReason::LeaseExpired => rivals
                .filter(|other| other.started() > ended.stamp)
                .min_by_key(|other| other.started()),
            EndReason::Outclaimed => rivals
                .filter(|other| {
                    other.started() < session.started()
                        && other
                            .ended()
                            .is_none_or(|end| end.stamp > session.started())
                })
                .min_by_key(|other| other.started()),
            EndReason::Submitted
            | EndReason::Reviewed
            | EndReason::Supervised
            | EndReason::Released
            | EndReason::TimedOut
            | EndReason::Failed
            | EndReason::Cancelled
            | EndReason::Interrupted
            | EndReason::Diagnosed
            | EndReason::MachineFault(_) => None,
        }
    }

    /// The policy's `[claims] lease`.
    pub fn lease(&self) -> Duration {
        self.policy().map_or_else(
            || Policy::default_policy().claims.lease,
            |document| document.policy.claims.lease,
        )
    }

    /// The live sessions whose claims a daemon on `device` may take over at `now_ms`: those on
    /// other devices of its principal that are gone. A session of another principal never
    /// expires here, since only that principal's daemons may end it.
    pub fn expired(
        &self,
        device: DeviceKey,
        presence: &Presence,
        now_ms: u64,
    ) -> BTreeSet<SessionId> {
        let lease = self.lease();
        self.live_sessions()
            .filter(|session| {
                self.may_take_over(device, session)
                    && presence.gone(session.device(), lease, now_ms)
            })
            .map(Session::id)
            .collect()
    }

    /// Whether a daemon on `device` takes over `session` once its device is gone: whether it runs
    /// on another device of the same principal.
    fn may_take_over(&self, device: DeviceKey, session: &Session) -> bool {
        session.device() != device
            && self
                .principal_of(&device)
                .is_some_and(|principal| self.principal_of(&session.device()) == Some(principal))
    }

    /// Refuses a session on `task` in `role` from a daemon on `device` while a live session holds
    /// it that no takeover could end: one on `device` itself, or one of another principal. Whether
    /// the devices of the others are gone only the daemon knows ([`State::claimable`]).
    pub fn ensure_takeable(
        &self,
        item: TaskId,
        role: &SessionRole,
        device: DeviceKey,
    ) -> Result<(), TaskClaimed> {
        let kept = self
            .sessions_of(item)
            .filter(|session| session.is_live() && session.role == *role)
            .filter(|session| !self.may_take_over(device, session))
            .min_by_key(|session| session.started());
        match kept {
            Some(holder) => Err(TaskClaimed {
                item,
                role: role.clone(),
                holder: self.actor_label(&holder.actor()),
            }),
            None => Ok(()),
        }
    }

    /// Whether a live session holds the claim on `task` in `role`, leaving out the `expired` ones
    /// ([`State::expired`]), whose claims the asking daemon would take over.
    pub fn held(&self, item: TaskId, role: &SessionRole, expired: &BTreeSet<SessionId>) -> bool {
        self.sessions_of(item).any(|session| {
            session.is_live() && session.role == *role && !expired.contains(&session.id())
        })
    }

    /// The claim that holds the merge of the reviewed `commit` of `task`, as a daemon on `device`
    /// sees it at `now_ms`: of the claims on it by devices that meet `[merge] requires`
    /// ([`State::may_merge`]), the earliest whose device is `device` itself or is not gone. Its device makes the merge; with none, a device that can make it claims it. A
    /// device that comes back holds its claim again, so devices that reach each other never merge
    /// at once.
    pub fn merge_holder(
        &self,
        item: TaskId,
        commit: CommitId,
        device: DeviceKey,
        presence: &Presence,
        now_ms: u64,
    ) -> Option<&MergeClaim> {
        let lease = self.lease();
        self.task_including_archived(item)?
            .merge_claims()
            .filter(|claim| claim.commit == commit && self.may_merge(claim.device))
            .filter(|claim| claim.device == device || !presence.gone(claim.device, lease, now_ms))
            .min_by_key(|claim| claim.stamp)
    }

    /// Whether a daemon on `device` may start a session on `task` in `role` at `now_ms`, and which
    /// sessions it must end `LeaseExpired` first to take their claim over: the live ones that claim
    /// it on other devices of its principal that are gone. Refused while any other live session
    /// claims it, since its device is there or belongs to another principal, whose daemons alone
    /// may end it.
    pub fn claimable(
        &self,
        item: TaskId,
        role: &SessionRole,
        device: DeviceKey,
        presence: &Presence,
        now_ms: u64,
    ) -> Result<Vec<SessionId>, TaskClaimed> {
        let expired = self.expired(device, presence, now_ms);
        let mut claimants: Vec<&Session> = self
            .sessions_of(item)
            .filter(|session| session.is_live() && session.role == *role)
            .collect();
        claimants.sort_by_key(|session| session.started());
        if let Some(holder) = claimants
            .iter()
            .find(|claimant| !expired.contains(&claimant.id()))
        {
            return Err(TaskClaimed {
                item,
                role: role.clone(),
                holder: self.actor_label(&holder.actor()),
            });
        }
        Ok(claimants.into_iter().map(Session::id).collect())
    }
}
