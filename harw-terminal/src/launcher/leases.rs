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
    Released,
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

    /// Execute the final image release while the reservation is locked against RECOVER.
    pub(super) fn release<T>(
        &mut self,
        id: &str,
        release: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        let reserved = self
            .active
            .get_mut(id)
            .filter(|row| row.phase == Phase::Committed)
            .ok_or_else(|| {
                io::Error::other("terminal reservation was cancelled before image release")
            })?;
        let result = release()?;
        reserved.phase = Phase::Released;
        Ok(result)
    }

    pub(super) fn released(&self, id: &str) -> bool {
        self.active
            .get(id)
            .is_some_and(|row| row.phase == Phase::Released)
    }

    pub(super) fn cancel_active(&mut self, id: &str) -> bool {
        let Some(reserved) = self.active.get_mut(id) else {
            return false;
        };
        reserved.cancel();
        true
    }

    pub(super) fn cancel_all(&mut self) {
        for reserved in self.active.values_mut() {
            reserved.cancel();
        }
    }

    pub(super) fn retire(&mut self, id: &str) {
        self.active.remove(id);
    }
}

impl Reservation {
    fn cancel(&mut self) {
        self.phase = Phase::Cancelled;
        let _ = self.socket.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    #[test]
    fn observation_requires_the_exact_released_reservation() -> io::Result<()> {
        let (_, socket) = UnixStream::pair()?;
        let mut leases = Leases::new();
        let id = leases.prepare(&socket)?;
        assert!(!leases.released(&id));
        leases.commit(&id)?;
        assert!(!leases.released(&id));
        leases.release(&id, || Ok(()))?;
        assert!(leases.released(&id));
        assert!(!leases.released("another"));
        assert!(leases.cancel_active(&id));
        assert!(!leases.released(&id));
        leases.retire(&id);
        assert!(!leases.released(&id));
        Ok(())
    }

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

#[cfg(test)]
#[test]
fn recover_after_master_handoff_fences_the_exec_release() -> io::Result<()> {
    use std::io::{Read as _, Write as _};
    let (mut client, mut launcher) = UnixStream::pair()?;
    let mut leases = Leases::new();
    let id = leases.prepare(&launcher)?;
    leases.commit(&id)?;
    // Observe the handoff on a real socket before allowing RECOVER to win.
    launcher.write_all(b"M")?;
    let mut handoff = [0];
    client.read_exact(&mut handoff)?;
    assert_eq!(handoff, [b'M']);
    assert!(leases.cancel_active(&id));
    let released = std::cell::Cell::new(false);
    assert!(
        leases
            .release(&id, || {
                released.set(true);
                Ok(())
            })
            .is_err()
    );
    assert!(!released.get());
    Ok(())
}
