//! Reuse the fleet journal for one immutable, source-bound C1 reservation.

use harw_protocol::fleet_process::ProcessPlacement;
use serde::{Deserialize, Serialize};

use super::*;

const RESERVATION_SECONDS: u64 = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessReservation {
    pub control: Control,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProcessRecord {
    actor: Member,
    id: String,
    expires_at: u64,
}

impl FleetSnapshot {
    pub(super) fn processes_valid(&self) -> bool {
        self.processes.len() <= self.controls.len()
            && !duplicate(
                self.processes
                    .iter()
                    .map(|record| (&record.actor, &record.id)),
            )
            && self.processes.iter().all(|record| {
                record.expires_at != 0
                    && self
                        .controls
                        .iter()
                        .any(|row| row.actor == record.actor && row.id == record.id)
            })
    }
}

impl HubJournal {
    #[cfg(feature = "hub-fleet-hosted-turns")]
    pub(in crate::fleet) fn has_reserved_process(&self, actor: &Member, id: &str) -> Result<bool> {
        Ok(self
            .snapshot(actor)?
            .processes
            .iter()
            .any(|row| row.actor == *actor && row.id == id))
    }

    /// Reserve only after observing the original device's live, granted
    /// process offer on the exact adopted worker. An existing receipt is
    /// retained with its original deadline across attempts and handover.
    pub fn reserve_process(
        &mut self,
        actor: &Member,
        placement: &ProcessPlacement,
        now: u64,
    ) -> Result<ProcessReservation> {
        let worker = PeerBinding::from(&placement.worker);
        let state = self.snapshot(actor)?;
        let id = &placement.receipt.request_id;
        if state
            .processes
            .iter()
            .any(|record| record.actor == *actor && record.id == *id)
        {
            return self.lookup_process(&worker, actor, placement, now);
        }
        let control = self.process_control(&worker, actor, placement)?;
        let expires_at = now
            .checked_add(RESERVATION_SECONDS)
            .ok_or(FleetError::Invalid)?;
        if self.reserve_control(actor, control.clone())? != Admission::New {
            return Err(FleetError::Conflict);
        }
        self.state
            .as_mut()
            .ok_or(FleetError::Invalid)?
            .processes
            .push(ProcessRecord {
                actor: actor.clone(),
                id: id.clone(),
                expires_at,
            });
        Ok(ProcessReservation {
            control,
            expires_at,
        })
    }

    pub fn lookup_process(
        &self,
        worker: &PeerBinding,
        actor: &Member,
        placement: &ProcessPlacement,
        now: u64,
    ) -> Result<ProcessReservation> {
        let state = self.snapshot(actor)?;
        let control = self.process_control(worker, actor, placement)?;
        let record = state
            .processes
            .iter()
            .find(|row| row.actor == *actor && row.id == control.id)
            .ok_or(FleetError::Denied)?;
        let original = state
            .controls
            .iter()
            .find(|row| row.same_operation(&control))
            .ok_or(FleetError::Invalid)?;
        if !control.same_input(original) {
            return Err(FleetError::Conflict);
        }
        if now >= record.expires_at {
            return Err(FleetError::Stale);
        }
        Ok(ProcessReservation {
            control,
            expires_at: record.expires_at,
        })
    }

    fn process_control(
        &self,
        worker: &PeerBinding,
        actor: &Member,
        placement: &ProcessPlacement,
    ) -> Result<Control> {
        if placement.fleet != self.fleet
            || placement.tenant != actor.tenant
            || *worker != PeerBinding::from(&placement.worker)
        {
            return Err(FleetError::Denied);
        }
        self.require_adopted_worker(worker, placement.worker_epoch)?;
        Ok(Control {
            fleet: self.fleet.clone(),
            actor: actor.clone(),
            worker: worker.clone(),
            worker_epoch: placement.worker_epoch,
            id: placement.receipt.request_id.clone(),
            digest: placement.digest().map_err(|_| FleetError::Invalid)?,
            hub: self.active()?.clone(),
        })
    }
}
