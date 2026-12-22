//! Coordinator-local review tickets hold a digest only. No raw preference,
//! receipt, policy, seed or source is copied into this per-instance window.

use std::{sync::Mutex, time::Duration};

use super::*;

const LIMIT: usize = 256;

#[derive(Clone, Copy)]
pub(super) struct Deadline {
    pub wall: Timestamp,
    local: Instant,
}

impl Deadline {
    pub fn new(until: Timestamp) -> Result<Self, HostError> {
        let start = Instant::now();
        let now = Timestamp::now();
        let wall = until.min(
            now.checked_add(SignedDuration::from_secs(90))
                .map_err(|_| HostError::Revoked)?,
        );
        let remaining = u64::try_from(wall.as_nanosecond() - now.as_nanosecond())
            .map_err(|_| HostError::Revoked)?;
        Ok(Self {
            wall,
            local: start + Duration::from_nanos(remaining),
        })
    }

    pub fn active(self) -> bool {
        Timestamp::now() < self.wall && Instant::now() < self.local
    }
}

#[derive(Default)]
pub(super) struct Tickets(Mutex<HashMap<String, (ContentDigest, Deadline)>>);

impl Tickets {
    pub fn issue(
        &self,
        bindings: &[ContentDigest],
        deadline: Deadline,
    ) -> Result<Vec<String>, HostError> {
        let mut tickets = self.0.try_lock().map_err(|_| HostError::Revoked)?;
        tickets.retain(|_, (_, old)| old.active());
        if !deadline.active() || tickets.len().saturating_add(bindings.len()) > LIMIT {
            return Err(HostError::Busy("Learning review unavailable".into()));
        }
        let mut issued = Vec::new();
        for binding in bindings {
            let mut input = [0; 32];
            getrandom::fill(&mut input).map_err(|_| HostError::Revoked)?;
            let token = ContentDigest::of(&input).to_string();
            if tickets.contains_key(&token) {
                return Err(HostError::Revoked);
            }
            tickets.insert(token.clone(), (*binding, deadline));
            issued.push(token);
        }
        Ok(issued)
    }

    pub fn take(&self, token: &str) -> Result<(ContentDigest, Deadline), HostError> {
        self.0
            .try_lock()
            .map_err(|_| HostError::Revoked)?
            .remove(token)
            .filter(|(_, deadline)| deadline.active())
            .ok_or(HostError::Revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_tickets_expire_and_do_not_survive_consumption_or_restart() -> Result<(), HostError> {
        let table = Tickets::default();
        let row = ContentDigest::of(b"exact pending item");
        let deadline = Deadline::new(Timestamp::MAX)?;
        let fresh = table.issue(&[row], deadline)?;
        assert_eq!(fresh[0].len(), 64);
        assert!(Tickets::default().take(&fresh[0]).is_err());
        assert_eq!(table.take(&fresh[0])?.0, row);
        assert!(table.take(&fresh[0]).is_err());
        assert!(
            table
                .issue(
                    &[row],
                    Deadline {
                        local: Instant::now(),
                        ..deadline
                    }
                )
                .is_err()
        );
        assert!(
            table
                .issue(
                    &[row],
                    Deadline {
                        wall: Timestamp::MIN,
                        ..deadline
                    }
                )
                .is_err()
        );
        Ok(())
    }
}
