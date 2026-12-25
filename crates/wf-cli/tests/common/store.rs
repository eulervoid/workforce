//! The store of a sandbox, written into as several devices of its principal.

use wf_core::event::{DeviceBound, Event, EventBody, InviteCreated, InviteKind};
use wf_core::id::WorkforceId;
use wf_core::identity::{Actor, DeviceSigner, InviteSigner, PrincipalSigner, Signed};
use wf_store::{RedbStore, Replica};

use super::{Sandbox, read_key};

/// The store of the sandbox's workforce, written as its daemon and another device of the
/// principal would.
pub struct Store {
    replica: Replica<RedbStore>,
    workforce: WorkforceId,
    principal: PrincipalSigner,
    device: DeviceSigner,
}

impl Store {
    pub fn open(sandbox: &Sandbox) -> Self {
        let id = sandbox.json(&["status"])["id"]
            .as_str()
            .unwrap()
            .to_string();
        let directory = sandbox.data.join("workforce").join(&id);
        let workforce: WorkforceId = id.parse().unwrap();
        Self {
            replica: Replica::open(
                RedbStore::open(directory.join("store.redb")).unwrap(),
                workforce,
            )
            .unwrap(),
            workforce,
            principal: PrincipalSigner::from_bytes(&read_key(&directory.join("principal.key")))
                .unwrap(),
            device: DeviceSigner::from_bytes(&read_key(
                &sandbox.data.join("workforce/keys/device.key"),
            ))
            .unwrap(),
        }
    }

    fn actor(&self) -> Actor {
        Actor::Principal(self.principal.key())
    }

    /// Writes `body` from this device.
    pub fn here(&mut self, body: EventBody) -> Event {
        let actor = self.actor();
        self.replica
            .author(&self.device, actor, wf_store::now_ms(), body)
            .unwrap()
    }

    /// Writes `body` from `device`, another device of the principal.
    pub fn on(&mut self, device: &DeviceSigner, body: EventBody) -> Event {
        let event = self
            .replica
            .state()
            .builder(device.key(), self.actor(), wf_store::now_ms())
            .unwrap()
            .sign(device, body)
            .unwrap();
        self.replica.receive(event.clone()).unwrap();
        event
    }

    /// Binds a second device to the principal, as `wf device join` would.
    pub fn bind_another_device(&mut self) -> DeviceSigner {
        let secret = InviteSigner::generate([7; 32]);
        let invite = self.here(EventBody::InviteCreated(
            Signed::sign(
                &self.principal,
                Some(self.workforce),
                InviteCreated {
                    kind: InviteKind::Device,
                    invite: secret.key(),
                    expires_ms: wf_store::now_ms() + 60 * 60 * 1000,
                },
            )
            .unwrap(),
        ));
        let other = DeviceSigner::from_bytes(&[8; 32]).unwrap();
        let proof = secret
            .prove(self.workforce, invite.id(), other.key())
            .unwrap();
        let bound = self
            .replica
            .state()
            .builder(other.key(), self.actor(), wf_store::now_ms())
            .unwrap()
            .depending_on(invite.id())
            .sign(
                &other,
                EventBody::DeviceBound(DeviceBound {
                    invite: invite.id(),
                    proof,
                }),
            )
            .unwrap();
        self.replica.receive(bound).unwrap();
        other
    }
}
