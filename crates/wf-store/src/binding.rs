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
        if state.principal_of(&device).is_none() {
            return DeviceBinding::NotBound;
        }
        match state.invite(&invite) {
            Some(known) if known.redeemed_by.contains(&device) => DeviceBinding::BoundByInvite,
            Some(_) | None => DeviceBinding::BoundWithoutInvite,
        }
    }

    /// Writes the events that make `signer` a device of the workforce: the binding with the
    /// invite, then its profile. A device invite binds it to the principal who signed the invite,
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
            InviteKind::Member { .. } => (
                Actor::Principal(accepted.signer),
                EventBody::MemberJoined(MemberJoined {
                    invite,
                    proof,
                    accepted,
                }),
            ),
        };
        match self.binding_of(signer.key(), invite) {
            DeviceBinding::BoundWithoutInvite => return Err(BindError::AlreadyJoined),
            DeviceBinding::BoundByInvite => {}
            DeviceBinding::NotBound => {
                self.author(signer, actor.clone(), now_ms, binding)?;
            }
        }
        let has_profile = self
            .state()
            .devices()
            .any(|info| info.device == signer.key() && info.profile.is_some());
        if !has_profile {
            self.author(signer, actor, now_ms, EventBody::DeviceProfile(profile))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wf_core::identity::PrincipalSigner;
    use wf_core::testing::Fixture;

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
}
