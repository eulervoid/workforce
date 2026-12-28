//! Which devices the protocols answer: those bound to a member of the workforce that were not
//! removed.
//!
//! A removed device is told so as it is refused. Its own log cannot say it, since every device
//! that knows of the removal refuses to sync with it: the refusal carries what the principal
//! signed, which the device checks against its log ([`State::shows_removal`]).
//!
//! [`State::shows_removal`]: wf_core::state::State::shows_removal

use iroh::endpoint::{Connection, ConnectionError};
use wf_core::encoding;
use wf_core::identity::DeviceKey;
use wf_core::removal::{SignedRemoval, Standing};

use crate::log::{LogError, SyncLog};

const FORBIDDEN: u32 = 403;
const REMOVED: u32 = 410;

/// Why a device is not answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// It is not bound to a member of the workforce.
    NotAMember,
    /// It was removed, by itself or with its member, by what this says.
    Removed(SignedRemoval),
}

/// Whether the workforce of `log` answers `device`, on any protocol but joining.
pub async fn admit<L: SyncLog>(
    log: &L,
    device: DeviceKey,
) -> Result<Result<(), Refusal>, LogError> {
    Ok(match log.standing_of(device).await? {
        Standing::Bound => Ok(()),
        Standing::Removed(signed) => Err(Refusal::Removed(signed)),
        Standing::Unknown => Err(Refusal::NotAMember),
    })
}

impl Refusal {
    /// The code and the reason a connection is closed with.
    fn to_close(&self) -> (u32, Vec<u8>) {
        match self {
            Refusal::NotAMember => (FORBIDDEN, b"not a member".to_vec()),
            Refusal::Removed(signed) => match encoding::encode(signed) {
                Ok(encoded) => (REMOVED, encoded),
                Err(_) => (FORBIDDEN, b"removed".to_vec()),
            },
        }
    }

    fn from_close(code: u64, reason: &[u8]) -> Option<Self> {
        if code == u64::from(FORBIDDEN) {
            Some(Refusal::NotAMember)
        } else if code == u64::from(REMOVED) {
            encoding::decode(reason).ok().map(Refusal::Removed)
        } else {
            None
        }
    }

    pub(crate) fn close(&self, connection: &Connection) {
        let (code, reason) = self.to_close();
        connection.close(code.into(), &reason);
    }

    /// What the peer closed `connection` for, if it refused this device.
    pub(crate) fn received(connection: &Connection) -> Option<Self> {
        let ConnectionError::ApplicationClosed(close) = connection.close_reason()? else {
            return None;
        };
        Self::from_close(close.error_code.into_inner(), &close.reason)
    }
}

#[cfg(test)]
mod tests {
    use wf_core::testing::{Fixture, member_removal};

    use super::*;

    #[test]
    fn a_refusal_arrives_as_it_was_sent() {
        let fixture = Fixture::new(2);
        let of_device = fixture.remove_device(0, fixture.devices[1].key());
        let of_member = member_removal(
            &fixture.founder,
            fixture.workforce(),
            fixture.devices[0].key(),
            fixture.member.key(),
        );
        let removals = [of_device, of_member]
            .map(|body| Refusal::Removed(SignedRemoval::of(&body).expect("a removal")));
        for refusal in [Refusal::NotAMember].into_iter().chain(removals) {
            let (code, reason) = refusal.to_close();
            // More than fits into one packet next to the rest would be cut off.
            assert!(reason.len() < 512, "{}", reason.len());
            assert_eq!(Refusal::from_close(code.into(), &reason), Some(refusal));
        }
        assert_eq!(Refusal::from_close(REMOVED.into(), b"garbage"), None);
        assert_eq!(Refusal::from_close(500, b"sync failed"), None);
    }
}
