//! Each new durable reservation has at most one issuing process's monotonic
//! deadline. A restart or handover cannot restore an elapsed-time witness.

use super::*;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    actor: Member,
    worker: PeerBinding,
    worker_epoch: NonZeroU64,
    id: String,
    digest: Digest,
    hub: PeerBinding,
    generation: u64,
}

impl From<&Control> for Key {
    fn from(control: &Control) -> Self {
        Self {
            actor: control.actor.clone(),
            worker: control.worker.clone(),
            worker_epoch: control.worker_epoch,
            id: control.id.clone(),
            digest: control.digest,
            hub: control.hub.endpoint.clone(),
            generation: control.hub.generation,
        }
    }
}

#[derive(Default)]
pub(super) struct ReservationLeases(Mutex<Leases>);

#[derive(Default)]
struct Leases {
    generation: u64,
    rows: BTreeMap<Key, Instant>,
}

impl Leases {
    fn advance(&mut self, key: &Key, now: Instant) -> Result<()> {
        if self.generation > key.generation {
            return Err(FleetError::Stale);
        }
        self.generation = key.generation;
        self.rows.retain(|row, end| {
            *end > now && row.hub == key.hub && row.generation == key.generation
        });
        Ok(())
    }
}

impl ReservationLeases {
    pub(super) fn after_persist<T>(
        &self,
        started: Instant,
        ttl: Duration,
        durable: Result<(T, Control, Admission)>,
    ) -> Result<T> {
        let (reply, control, admission) = durable?;
        if admission == Admission::New {
            let deadline = started.checked_add(ttl).ok_or(FleetError::Invalid)?;
            let now = Instant::now();
            if now >= deadline {
                return Err(FleetError::Stale);
            }
            let key = Key::from(&control);
            let mut leases = self.0.lock().map_err(|_| FleetError::Unavailable)?;
            leases.advance(&key, now)?;
            if leases.rows.len() >= super::super::machine::MAX_OUTCOMES {
                return Err(FleetError::Capacity);
            }
            if leases.rows.contains_key(&key) {
                return Err(FleetError::Conflict);
            }
            leases.rows.insert(key, deadline);
        }
        Ok(reply)
    }

    pub(super) fn remaining_seconds(&self, control: &Control, now: Instant) -> Result<u64> {
        let key = Key::from(control);
        let mut leases = self.0.lock().map_err(|_| FleetError::Unavailable)?;
        leases.advance(&key, now)?;
        let deadline = leases.rows.get(&key).ok_or(FleetError::Stale)?;
        let remainder = deadline.saturating_duration_since(now).as_secs();
        (remainder > 0)
            .then_some(remainder)
            .ok_or(FleetError::Stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation() -> Control {
        let peer = |name: &str, fingerprint| PeerBinding {
            node: name.into(),
            fingerprint: [fingerprint; 32],
            onion: format!("{name}.onion:443"),
        };
        Control {
            fleet: "fixture".into(),
            actor: Member {
                tenant: "tenant".into(),
                user: "user".into(),
                device: "device".into(),
                node: "owner".into(),
                fingerprint: [3; 32],
                issued_revision: 10,
            },
            worker: peer("worker", 1),
            worker_epoch: NonZeroU64::MIN,
            id: "old-request".into(),
            digest: [19; 32],
            hub: HubBinding {
                endpoint: peer("hub", 2),
                generation: 1,
                revision: 3,
            },
        }
    }

    #[test]
    fn wall_clock_rollback_and_replayed_reservations_cannot_renew_eligibility() {
        let table = ReservationLeases::default();
        let issued = Instant::now();
        let ttl = Duration::from_secs(120);
        let control = operation();
        assert_eq!(
            table.after_persist(issued, ttl, Ok(((), control.clone(), Admission::New))),
            Ok(())
        );
        let late = issued + Duration::from_secs(100);
        assert_eq!(table.remaining_seconds(&control, late), Ok(20));
        // The metadata path may still report a large wall-clock remainder
        // after a backwards adjustment. It cannot reset this deadline.
        assert_eq!(
            table.after_persist(late, ttl, Ok(((), control.clone(), Admission::Existing))),
            Ok(())
        );
        assert_eq!(table.remaining_seconds(&control, late), Ok(20));
        assert_eq!(
            table.remaining_seconds(&control, issued + ttl),
            Err(FleetError::Stale)
        );
        assert_eq!(
            table.after_persist(
                issued + ttl,
                ttl,
                Ok(((), control.clone(), Admission::Existing))
            ),
            Ok(())
        );
        assert_eq!(
            table.remaining_seconds(&control, issued + ttl),
            Err(FleetError::Stale)
        );
    }

    #[test]
    fn uncertain_reservation_restore_and_handover_have_no_issuance_witness() {
        let table = ReservationLeases::default();
        let now = Instant::now();
        let ttl = Duration::from_secs(120);
        let prior = operation();
        assert_eq!(
            table.after_persist::<()>(now, ttl, Err(FleetError::DurabilityUncertain)),
            Err(FleetError::DurabilityUncertain)
        );
        assert_eq!(table.remaining_seconds(&prior, now), Err(FleetError::Stale));
        assert_eq!(
            table.after_persist(now, ttl, Ok(((), prior.clone(), Admission::New))),
            Ok(())
        );
        let mut successor = prior.clone();
        successor.hub.generation += 1;
        let restored = ReservationLeases::default();
        assert_eq!(
            restored.after_persist(now, ttl, Ok(((), prior.clone(), Admission::Existing))),
            Ok(())
        );
        assert_eq!(
            restored.remaining_seconds(&prior, now),
            Err(FleetError::Stale)
        );
        assert_eq!(
            table.remaining_seconds(&successor, now),
            Err(FleetError::Stale)
        );
        assert_eq!(table.remaining_seconds(&prior, now), Err(FleetError::Stale));
    }
}
