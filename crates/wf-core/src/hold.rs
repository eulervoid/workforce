//! Holds pause work without touching an item (SPEC §9, Holds): while one covers an item, no
//! dispatcher starts a session on it or wakes a parked one. Sessions running when it is placed go
//! on, approved work still merges, and a session started by hand still starts.

use serde::{Deserialize, Serialize};

use crate::hlc::Hlc;
use crate::id::{BundleId, EventId};
use crate::identity::{DeviceKey, PrincipalKey};
use crate::item::{BundleState, Task};
use crate::state::State;

/// What a hold covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldScope {
    /// Every item, on every device. Placed and lifted by any member.
    Workforce,
    /// What this device's dispatcher would start; other devices go on. Placed and lifted by the
    /// device's principal.
    Device(DeviceKey),
}

/// A hold as its `HoldPlaced` placed it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    /// The id of the `HoldPlaced`, which a `HoldLifted` names.
    pub id: EventId,
    pub scope: HoldScope,
    pub note: Option<String>,
    /// The principal who placed it.
    pub by: PrincipalKey,
    pub placed: Hlc,
}

impl State {
    /// The holds that stand, the oldest first.
    pub fn holds(&self) -> Vec<&Hold> {
        let Some(workforce) = &self.workforce else {
            return Vec::new();
        };
        let mut standing: Vec<&Hold> = workforce
            .holds
            .values()
            .filter(|hold| !workforce.lifted_holds.contains(&hold.id))
            .collect();
        standing.sort_by_key(|hold| (hold.placed, hold.id));
        standing
    }

    /// The hold placed by the event `id`, whether it stands or was lifted.
    pub fn hold(&self, id: EventId) -> Option<&Hold> {
        self.workforce.as_ref()?.holds.get(&id)
    }

    /// Whether a workforce hold stands, which holds every open item.
    pub fn workforce_held(&self) -> bool {
        self.holds()
            .iter()
            .any(|hold| hold.scope == HoldScope::Workforce)
    }

    /// The bundle of `task` when it holds the task: while the bundle is not `open`, nothing starts
    /// a session on its members or wakes a parked one (SPEC §8, Bundles).
    pub fn held_by_bundle(&self, task: &Task) -> Option<BundleId> {
        let bundle = self.bundle_of(task)?;
        match bundle.state() {
            BundleState::Open => None,
            BundleState::Draft | BundleState::Done | BundleState::Cancelled => Some(bundle.id()),
        }
    }

    /// Whether a hold stands that keeps the dispatcher of `device` from starting or waking
    /// anything: one on the workforce or on the device.
    pub fn held_on(&self, device: DeviceKey) -> bool {
        self.holds_on(device).next().is_some()
    }

    /// The holds that stand on the workforce or on `device`, the oldest first.
    pub fn holds_on(&self, device: DeviceKey) -> impl Iterator<Item = &Hold> {
        self.holds()
            .into_iter()
            .filter(move |hold| match hold.scope {
                HoldScope::Workforce => true,
                HoldScope::Device(held) => held == device,
            })
    }
}
