//! Invite codes and the rules a member applies before letting a new device join.

use std::fmt;
use std::str::FromStr;

use data_encoding::BASE32_NOPAD;
use iroh_base::Signature;
use serde::{Deserialize, Serialize};

use crate::encoding;
use crate::id::{EventId, WorkforceId};
use crate::identity::{DeviceKey, InviteSigner, KeyError};
use crate::state::State;

/// The digit is the version of the format: it goes up whenever the layout of a code changes.
const PREFIX: &str = "wfi2";
/// What the prefixes of all versions start with.
const ANY_VERSION: &str = "wfi";
/// The bytes of the payload's hash that follow it, so that a mistyped code is not taken for
/// another one.
const CHECKSUM_LEN: usize = 4;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum InviteCodeError {
    #[error("an invite code starts with `{PREFIX}`")]
    WrongPrefix,
    #[error(
        "the invite code does not start with `{PREFIX}`: it is mistyped, or from another version of wf"
    )]
    OtherVersion,
    #[error("the invite code is mistyped or incomplete; copy it again")]
    Mistyped,
}

/// Why a member refuses to bind a device with an invite. Checked when the device asks to join,
/// not when its `DeviceBound` is admitted: expiry needs a clock and single use needs
/// coordination.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinRefusal {
    #[error("this device does not know the invite")]
    UnknownInvite,
    #[error("the invite has expired")]
    Expired,
    #[error("the invite has been used")]
    Redeemed,
    #[error("another device is joining with this invite right now")]
    Reserved,
    #[error("the proof is not valid for this device")]
    BadProof,
    #[error("this device does not serve that workforce")]
    NotServed,
    #[error("this device could not read its log")]
    Unreadable,
    #[error(
        "the invite was withdrawn: the device or the member that made it was removed, or who made it is no longer an owner"
    )]
    Withdrawn,
    #[error(
        "this device was removed from the workforce after the invite was made: it takes a new one"
    )]
    Removed,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    workforce: WorkforceId,
    invite: EventId,
    secret: [u8; 32],
    bootstrap: Vec<DeviceKey>,
}

fn checksum(payload: &[u8]) -> [u8; CHECKSUM_LEN] {
    let mut checksum = [0; CHECKSUM_LEN];
    checksum.copy_from_slice(&blake3::hash(payload).as_bytes()[..CHECKSUM_LEN]);
    checksum
}

/// What `wf invite device` prints and `wf join` reads: everything a new device needs to find the
/// workforce and prove it was invited.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteCode {
    pub workforce: WorkforceId,
    /// The `InviteCreated` event.
    pub invite: EventId,
    secret: [u8; 32],
    /// Devices to dial, the inviting one first.
    pub bootstrap: Vec<DeviceKey>,
}

impl fmt::Debug for InviteCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InviteCode")
            .field("workforce", &self.workforce)
            .field("invite", &self.invite)
            .field("secret", &"<redacted>")
            .field("bootstrap", &self.bootstrap)
            .finish()
    }
}

impl InviteCode {
    pub fn new(
        workforce: WorkforceId,
        invite: EventId,
        secret: &InviteSigner,
        bootstrap: Vec<DeviceKey>,
    ) -> Self {
        Self {
            workforce,
            invite,
            secret: secret.to_bytes(),
            bootstrap,
        }
    }

    /// Signs that `device` is the one meant by this invite.
    pub fn prove(&self, device: DeviceKey) -> Result<Signature, KeyError> {
        InviteSigner::from_bytes(&self.secret)?.prove(self.workforce, self.invite, device)
    }
}

impl fmt::Display for InviteCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut bytes = encoding::encode(&Payload {
            workforce: self.workforce,
            invite: self.invite,
            secret: self.secret,
            bootstrap: self.bootstrap.clone(),
        })
        .map_err(|_| fmt::Error)?;
        bytes.extend(checksum(&bytes));
        write!(
            formatter,
            "{PREFIX}{}",
            BASE32_NOPAD.encode(&bytes).to_ascii_lowercase()
        )
    }
}

impl FromStr for InviteCode {
    type Err = InviteCodeError;

    fn from_str(text: &str) -> Result<Self, InviteCodeError> {
        let text = text.trim();
        let Some(body) = text.strip_prefix(PREFIX) else {
            return Err(if text.starts_with(ANY_VERSION) {
                InviteCodeError::OtherVersion
            } else {
                InviteCodeError::WrongPrefix
            });
        };
        let bytes = BASE32_NOPAD
            .decode(body.to_ascii_uppercase().as_bytes())
            .map_err(|_| InviteCodeError::Mistyped)?;
        let (payload, expected) = bytes
            .split_last_chunk::<CHECKSUM_LEN>()
            .ok_or(InviteCodeError::Mistyped)?;
        if checksum(payload) != *expected {
            return Err(InviteCodeError::Mistyped);
        }
        let payload: Payload = encoding::decode(payload).map_err(|_| InviteCodeError::Mistyped)?;
        Ok(Self {
            workforce: payload.workforce,
            invite: payload.invite,
            secret: payload.secret,
            bootstrap: payload.bootstrap,
        })
    }
}

impl State {
    /// The handshake rules for letting `device` join with `invite`, as of `now_ms`. Reservations
    /// by joins in progress are tracked by whoever serves the handshake.
    pub fn check_join(
        &self,
        invite: &EventId,
        device: DeviceKey,
        proof: &Signature,
        now_ms: u64,
    ) -> Result<(), JoinRefusal> {
        let workforce = self.workforce_id().ok_or(JoinRefusal::NotServed)?;
        let known = self.invite(invite).ok_or(if self.is_void_invite(invite) {
            JoinRefusal::Withdrawn
        } else {
            JoinRefusal::UnknownInvite
        })?;
        if known
            .key
            .verify_proof(workforce, *invite, device, proof)
            .is_err()
        {
            return Err(JoinRefusal::BadProof);
        }
        if now_ms >= known.expires_ms {
            return Err(JoinRefusal::Expired);
        }
        if !self.lets_in(*invite, device) {
            return Err(JoinRefusal::Removed);
        }
        // The device that redeemed the invite may ask again: its join may not have finished.
        if known.redeemed_by.iter().any(|redeemer| *redeemer != device) {
            return Err(JoinRefusal::Redeemed);
        }
        if known.redeemed_by.is_empty() && self.is_withdrawn(known) {
            return Err(JoinRefusal::Withdrawn);
        }
        Ok(())
    }
}
