//! The launcher assigns an ID only after reserving that lease. No incoming
//! work request can name an existing or retired launcher-assigned ID.

use std::collections::BTreeMap;
use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

struct Reservation {
    socket: UnixStream,
    phase: Phase,
}

#[derive(PartialEq, Eq)]
enum Phase {
    Prepared,
    Committed,
    Cancelled,
}

pub(super) struct Leases {
    prefix: String,
    sequence: u32,
    active: BTreeMap<String, Reservation>,
}

impl Leases {
    pub(super) fn new() -> Self {
        // A UUID-derived incarnation prefix and strictly increasing 32-bit sequence.
        // No ID repeats within one incarnation, including after verified cleanup.
        let random = uuid::Uuid::new_v4().simple().to_string();
        Self {
            prefix: random[..24].to_owned(),
            sequence: 0,
            active: BTreeMap::new(),
        }
    }

    pub(super) fn prepare(&mut self, socket: &UnixStream) -> io::Result<String> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| io::Error::other("terminal launcher lease counter exhausted"))?;
        let id = format!("{}{:08x}", self.prefix, self.sequence);
        self.active.insert(
            id.clone(),
            Reservation {
                socket: socket.try_clone()?,
                phase: Phase::Prepared,
            },
        );
        Ok(id)
    }

    pub(super) fn commit(&mut self, id: &str) -> io::Result<()> {
        let reserved = self
            .active
            .get_mut(id)
            .filter(|row| row.phase == Phase::Prepared)
            .ok_or_else(|| io::Error::other("terminal reservation was cancelled"))?;
        reserved.phase = Phase::Committed;
        Ok(())
    }

    pub(super) fn cancel_active(&mut self, id: &str) -> bool {
        let Some(reserved) = self.active.get_mut(id) else {
            return false;
        };
        reserved.phase = Phase::Cancelled;
        let _ = reserved.socket.shutdown(Shutdown::Both);
        true
    }

    pub(super) fn retire(&mut self, id: &str) {
        self.active.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    #[test]
    fn recovery_cancels_pending_commit_and_ids_cannot_be_reused() -> io::Result<()> {
        let mut leases = Leases::new();
        let (mut client, mut launcher) = UnixStream::pair()?;
        let recovered = leases.prepare(&launcher)?;
        client.write_all(&[crate::local::COMMIT])?;
        assert!(leases.cancel_active(&recovered));
        assert!(leases.commit(&recovered).is_err());
        // Even a commit already read from the buffer cannot undo cancel.
        let mut byte = [0];
        let _ = launcher.read(&mut byte);
        leases.retire(&recovered);
        assert!(!leases.cancel_active(&recovered));
        let delayed = leases.prepare(&launcher)?;
        assert_ne!(delayed, recovered);
        assert!(leases.commit(&recovered).is_err());
        leases.commit(&delayed)?;
        assert!(leases.commit(&delayed).is_err());
        Ok(())
    }
}
