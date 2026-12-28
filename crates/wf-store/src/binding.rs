//! Making this device a device of the workforce it joins with an invite.

use wf_core::event::{
    DeviceBound, DeviceProfile, EventBody, InviteKind, MemberAccepted, MemberJoined,
};
use wf_core::id::EventId;
use wf_core::identity::{Actor, DeviceKey, DeviceSigner, Signature, Signed};

use crate::replica::{AuthorError, Replica};
use crate::store::EventStore;

/// How far a device is in joining a workforce with an invite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceBinding {
    /// It never was, or it was removed.
    NotBound,
    /// Bound by redeeming this invite: a join that may not have finished.
    BoundByInvite,
    /// Bound, but not by redeeming this invite.
    BoundWithoutInvite,
}

#[derive(Debug, thiserror::Error)]
pub enum BindError {
    #[error("the invite is not in the log the member sent")]
    UnknownInvite,
    #[error("this machine has already joined the workforce")]
    AlreadyJoined,
    #[error(transparent)]
    Author(#[from] AuthorError),
}

impl<S: EventStore> Replica<S> {
    pub fn binding_of(&self, device: DeviceKey, invite: EventId) -> DeviceBinding {
        let state = self.state();
        if state.principal_of(&device).is_none() || state.is_removed(device) {
            return DeviceBinding::NotBound;
        }
        match state.invite(&invite) {
            Some(known) if known.redeemed_by.contains(&device) => DeviceBinding::BoundByInvite,
            Some(_) | None => DeviceBinding::BoundWithoutInvite,
        }
    }

    /// Writes the events that make `signer` a device of the workforce, also once more after it was
    /// removed: the binding with the invite, for whoever replaces a principal key the agents of
    /// that key, then its profile. A device invite binds it to the principal who signed the invite,
    /// by a `DeviceBound`; a member invite to the new member who signed `accepted`, by a
    /// `MemberJoined`. Which one the invite is, the joiner learns only from the log it received,
    /// so it brings `accepted` either way. What is already there is not written again, so a join
    /// that stopped halfway can be run again.
    pub fn bind_device(
        &mut self,
        signer: &DeviceSigner,
        invite: EventId,
        proof: Signature,
        accepted: Signed<MemberAccepted>,
        profile: DeviceProfile,
        now_ms: u64,
    ) -> Result<(), BindError> {
        let known = self
            .state()
            .invite(&invite)
            .ok_or(BindError::UnknownInvite)?;
        let (actor, binding) = match known.kind {
            InviteKind::Device => (
                Actor::Principal(known.principal),
                EventBody::DeviceBound(DeviceBound { invite, proof }),
            ),
            InviteKind::Member { .. } | InviteKind::Replacement { .. } => (
                Actor::Principal(accepted.signer),
                EventBody::MemberJoined(MemberJoined {
                    invite,
                    proof,
                    accepted,
                }),
            ),
        };
        let is_new = match self.binding_of(signer.key(), invite) {
            DeviceBinding::BoundWithoutInvite => return Err(BindError::AlreadyJoined),
            DeviceBinding::BoundByInvite => false,
            DeviceBinding::NotBound => {
                self.author(signer, actor.clone(), now_ms, binding)?;
                true
            }
        };
        for agent in (self.state()).agents_to_take_over(invite, actor.principal()) {
            self.author(
                signer,
                actor.clone(),
                now_ms,
                EventBody::AgentDefined(agent),
            )?;
        }
        let has_profile = self
            .state()
            .devices()
            .any(|info| info.device == signer.key() && info.profile.is_some());
        // One from before it was removed is not what this join says.
        if is_new || !has_profile {
            self.author(signer, actor, now_ms, EventBody::DeviceProfile(profile))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wf_core::identity::PrincipalSigner;
    use wf_core::testing::{
        Fixture, define_agent, member_removal, removal, replacement_invited_by,
    };

    use super::*;
    use crate::RedbStore;

    fn profile() -> DeviceProfile {
        DeviceProfile {
            name: "bobs-laptop".into(),
            hardware: "os:linux".into(),
            agents: Default::default(),
            max_sessions: 1,
        }
    }

    /// A replica of the joiner that received the log of the fixture with `invite` in it.
    fn joiner_replica(fixture: &Fixture, invite: &wf_core::event::Event) -> Replica<RedbStore> {
        let mut replica =
            Replica::open(RedbStore::in_memory().unwrap(), fixture.workforce()).unwrap();
        replica.receive(fixture.genesis.clone()).unwrap();
        replica.receive(invite.clone()).unwrap();
        replica
    }

    fn accepted(
        fixture: &Fixture,
        principal: &PrincipalSigner,
        invite: EventId,
        device: DeviceKey,
    ) -> Signed<MemberAccepted> {
        Signed::sign(
            principal,
            Some(fixture.workforce()),
            MemberAccepted { invite, device },
        )
        .unwrap()
    }

    #[test]
    fn a_member_invite_makes_the_joiner_a_new_member_and_running_it_again_writes_nothing() {
        let fixture = Fixture::new(1);
        let (invite, secret) = fixture.member_invite(&fixture.state(), "bob", 1_000, 1_000_000);
        let mut replica = joiner_replica(&fixture, &invite);
        let device = DeviceSigner::from_bytes(&[70; 32]).unwrap();
        let bob = PrincipalSigner::from_bytes(&[71; 32]).unwrap();
        let proof = secret
            .prove(fixture.workforce(), invite.id(), device.key())
            .unwrap();
        let accepted = accepted(&fixture, &bob, invite.id(), device.key());

        for _ in 0..2 {
            replica
                .bind_device(
                    &device,
                    invite.id(),
                    proof,
                    accepted.clone(),
                    profile(),
                    2_000,
                )
                .unwrap();
        }
        let state = replica.state();
        assert_eq!(state.principal_of(&device.key()), Some(bob.key()));
        let member = state.member(&bob.key()).expect("bob is a member");
        assert_eq!(member.handle.as_str(), "bob");
        assert!(member.devices.contains(&device.key()));
        let own: Vec<&str> = replica
            .store()
            .feed_since(&device.key(), 0)
            .unwrap()
            .iter()
            .map(|id| replica.store().event(id).unwrap().unwrap())
            .map(|event| event.content.body.name())
            .collect();
        assert_eq!(own, ["MemberJoined", "DeviceProfile"]);
    }

    #[test]
    fn a_device_invite_binds_the_joiner_to_the_inviter_whatever_it_accepted() {
        let fixture = Fixture::new(1);
        let (invite, secret) = fixture.invite(&fixture.state(), 1_000, 1_000_000);
        let mut replica = joiner_replica(&fixture, &invite);
        let device = DeviceSigner::from_bytes(&[70; 32]).unwrap();
        let unused = PrincipalSigner::from_bytes(&[71; 32]).unwrap();
        let proof = secret
            .prove(fixture.workforce(), invite.id(), device.key())
            .unwrap();
        let accepted = accepted(&fixture, &unused, invite.id(), device.key());

        replica
            .bind_device(&device, invite.id(), proof, accepted, profile(), 2_000)
            .unwrap();
        let state = replica.state();
        assert_eq!(
            state.principal_of(&device.key()),
            Some(fixture.founder.key())
        );
        assert!(state.member(&unused.key()).is_none());
    }

    #[test]
    fn a_removed_device_takes_over_the_agents_of_the_key_it_replaces() {
        let fixture = Fixture::new(1);
        let mut state = fixture.state();
        let (founder, member) = (&fixture.founder, &fixture.member);
        let (laptop, device) = (fixture.devices[0].key(), &fixture.member_device);
        let mut log = vec![fixture.apply_as_member(&mut state, 1_000, define_agent("coder"))];
        for body in [
            removal(founder, fixture.workforce(), laptop, device.key()),
            member_removal(founder, fixture.workforce(), laptop, member.key()),
        ] {
            log.push(fixture.apply(&mut state, 0, 1_001, body));
        }
        let (body, secret) = replacement_invited_by(&state, founder, member.key(), [6; 32]);
        let invite = fixture.apply(&mut state, 0, 1_002, body);
        log.push(invite.clone());
        let mut replica =
            Replica::open(RedbStore::in_memory().unwrap(), fixture.workforce()).unwrap();
        for event in [vec![fixture.genesis.clone()], log].concat() {
            replica.receive(event).unwrap();
        }

        let new_key = PrincipalSigner::from_bytes(&[71; 32]).unwrap();
        let proof = secret
            .prove(fixture.workforce(), invite.id(), device.key())
            .unwrap();
        let accepted = accepted(&fixture, &new_key, invite.id(), device.key());
        for _ in 0..2 {
            replica
                .bind_device(
                    device,
                    invite.id(),
                    proof,
                    accepted.clone(),
                    profile(),
                    2_000,
                )
                .unwrap();
        }
        assert_eq!(
            replica.state().principal_of(&device.key()),
            Some(new_key.key())
        );
        let written: Vec<&str> = (replica.store())
            .feed_since(&device.key(), 0)
            .unwrap()
            .iter()
            .map(|id| replica.store().event(id).unwrap().unwrap())
            .filter(|event| event.content.actor.principal() == new_key.key())
            .map(|event| event.content.body.name())
            .collect();
        assert_eq!(written, ["MemberJoined", "AgentDefined", "DeviceProfile"]);
    }
}
