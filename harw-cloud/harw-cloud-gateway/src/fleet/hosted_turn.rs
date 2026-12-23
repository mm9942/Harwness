//! Durable reservations and receipts for the hosted-turn workload.

use super::*;
use harw_protocol::fleet_turn::{FleetTurnReceipt, FleetTurnRoute, FleetWorkerPeer};
use harw_protocol::session_wire::SubmitResult;
use serde::{Deserialize, Serialize};

const RESERVATION_SECONDS: u64 = 120;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementObservation {
    pub worker: FleetWorkerPeer,
    pub worker_epoch: NonZeroU64,
    pub session: String,
    pub instance: String,
    pub owner_epoch: NonZeroU64,
    pub onion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostedTurnReservation {
    pub control: Control,
    pub route: FleetTurnRoute,
    pub expires_at: u64,
}

impl HostedTurnReservation {
    fn consistent(&self) -> bool {
        self.control.matches_route(&self.route) && self.expires_at > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HostedTurnRecord {
    actor: Member,
    id: String,
    route: FleetTurnRoute,
    expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HostedTurnResult {
    actor: Member,
    id: String,
    result: FleetTurnReceipt,
}

impl From<&FleetWorkerPeer> for PeerBinding {
    fn from(worker: &FleetWorkerPeer) -> Self {
        Self {
            node: worker.node.clone(),
            fingerprint: worker.fingerprint,
            onion: worker.onion.clone(),
        }
    }
}

impl Control {
    fn matches_route(&self, route: &FleetTurnRoute) -> bool {
        self.fleet == route.fleet
            && self.actor.tenant == route.tenant
            && self.worker.node == route.worker.node
            && self.worker.fingerprint == route.worker.fingerprint
            && self.worker.onion == route.worker.onion
            && self.worker_epoch == route.worker_epoch
    }
}

impl FleetSnapshot {
    pub(super) fn hosted_turns_valid(&self) -> bool {
        self.hosted_turns.len() <= self.controls.len()
            && !duplicate(self.hosted_turns.iter().map(|row| (&row.actor, &row.id)))
            && self.hosted_turns.iter().all(|row| {
                self.controls.iter().any(|control| {
                    control.actor == row.actor
                        && control.id == row.id
                        && row.expires_at > 0
                        && control.matches_route(&row.route)
                })
            })
            && self.placements.iter().all(|row| {
                row.hosted_turn
                    .as_ref()
                    .is_none_or(|(_, onion)| valid_id(onion))
            })
    }

    fn contains_route(&self, route: &FleetTurnRoute) -> bool {
        route.fleet == self.fleet
            && route.tenant == self.manager.tenant
            && self.placements.iter().any(|row| {
                row.worker.node == route.worker.node
                    && row.worker.fingerprint == route.worker.fingerprint
                    && row.worker.onion == route.worker.onion
                    && row.session == route.session.as_str()
                    && row.instance == route.instance
                    && row.owner_epoch == route.owner_epoch.get()
                    && row.generation == route.generation.get()
                    && row.hosted_turn.as_ref().is_some_and(|(epoch, onion)| {
                        *epoch == route.worker_epoch && *onion == route.onion
                    })
            })
    }
}

impl HubJournal {
    #[cfg(feature = "hub-fleet-hosted-turns")]
    pub(in crate::fleet) fn has_hosted_turn(&self, actor: &Member, id: &str) -> Result<bool> {
        Ok(self
            .snapshot(actor)?
            .hosted_turns
            .iter()
            .any(|row| row.actor == *actor && row.id == id))
    }

    pub(super) fn require_adopted_worker(
        &self,
        worker: &PeerBinding,
        epoch: NonZeroU64,
    ) -> Result<()> {
        self.active()?;
        if !self
            .current_role(Role::Worker, worker)
            .is_some_and(|grant| grant.matches_worker_epoch(Some(epoch)))
        {
            return Err(FleetError::Denied);
        }
        if !self.worker_adopted(worker) {
            return Err(FleetError::AwaitingWorkerAdoption);
        }
        Ok(())
    }

    /// Record the selected worker's authenticated report of its local host.
    /// Callers must verify the live channel and its active worker epoch.
    pub fn record_hosted_placement(
        &mut self,
        actor: &Member,
        observed: &PlacementObservation,
    ) -> Result<FleetTurnRoute> {
        self.snapshot(actor)?;
        let worker = PeerBinding::from(&observed.worker);
        self.require_adopted_worker(&worker, observed.worker_epoch)?;
        if !valid_id(&observed.instance)
            || !valid_id(&observed.onion)
            || !valid_id(observed.session.as_str())
        {
            return Err(FleetError::Invalid);
        }
        let session = observed
            .session
            .as_str()
            .try_into()
            .map_err(|_| FleetError::Invalid)?;
        let state = self.state.as_mut().ok_or(FleetError::Invalid)?;
        let position = state
            .placements
            .iter()
            .position(|row| row.worker == worker && row.session == observed.session.as_str());
        let owner_epoch = observed.owner_epoch.get();
        let hosted_turn = Some((observed.worker_epoch, observed.onion.clone()));
        let next_generation = if let Some(position) = position {
            let previous = &state.placements[position];
            if previous.owner_epoch > owner_epoch
                || (previous.owner_epoch == owner_epoch
                    && (previous.instance != observed.instance
                        || previous.hosted_turn != hosted_turn))
            {
                return Err(FleetError::Stale);
            }
            if previous.owner_epoch == owner_epoch {
                previous.generation
            } else {
                next(previous.generation)?
            }
        } else {
            if state.placements.len() == MAX_PLACEMENTS {
                return Err(FleetError::Capacity);
            }
            1
        };
        let entry = Placement {
            worker,
            session: observed.session.as_str().into(),
            instance: observed.instance.clone(),
            owner_epoch,
            generation: next_generation,
            hosted_turn,
        };
        if let Some(position) = position {
            state.placements[position] = entry;
        } else {
            state.placements.push(entry);
        }
        Ok(FleetTurnRoute {
            fleet: state.fleet.clone(),
            tenant: actor.tenant.clone(),
            worker: observed.worker.clone(),
            worker_epoch: observed.worker_epoch,
            session,
            instance: observed.instance.clone(),
            owner_epoch: observed.owner_epoch,
            generation: NonZeroU64::new(next_generation).ok_or(FleetError::Invalid)?,
            onion: observed.onion.clone(),
        })
    }

    pub fn reserve_hosted_turn(
        &mut self,
        actor: &Member,
        route: &FleetTurnRoute,
        id: &str,
        digest: Digest,
        now: u64,
    ) -> Result<HostedTurnReservation> {
        let state = self.snapshot(actor)?;
        let worker = PeerBinding::from(&route.worker);
        if let Some(row) = state
            .hosted_turns
            .iter()
            .find(|row| row.actor == *actor && row.id == id)
        {
            if row.route != *route {
                return Err(FleetError::Conflict);
            }
            return self.retained_hosted_turn(&worker, actor, id, digest);
        }
        if !state.contains_route(route) {
            return Err(FleetError::Stale);
        }
        let control = Control {
            fleet: self.fleet.clone(),
            actor: actor.clone(),
            worker,
            worker_epoch: route.worker_epoch,
            id: id.into(),
            digest,
            hub: self.active()?.clone(),
        };
        let expires_at = now
            .checked_add(RESERVATION_SECONDS)
            .ok_or(FleetError::Invalid)?;
        if self.reserve_control(actor, control.clone())? != Admission::New {
            return Err(FleetError::Conflict);
        }
        self.state
            .as_mut()
            .ok_or(FleetError::Invalid)?
            .hosted_turns
            .push(HostedTurnRecord {
                actor: actor.clone(),
                id: id.into(),
                route: route.clone(),
                expires_at,
            });
        Ok(HostedTurnReservation {
            control,
            route: route.clone(),
            expires_at,
        })
    }

    /// Only the currently adopted exact worker may read a live reservation.
    /// A successor returns its current binding for the retained operation.
    pub fn lookup_hosted_turn(
        &self,
        worker: &PeerBinding,
        actor: &Member,
        id: &str,
        digest: Digest,
        now: u64,
    ) -> Result<HostedTurnReservation> {
        let reservation = self.retained_hosted_turn(worker, actor, id, digest)?;
        if reservation.expires_at <= now {
            return Err(FleetError::Stale);
        }
        Ok(reservation)
    }

    fn retained_hosted_turn(
        &self,
        worker: &PeerBinding,
        actor: &Member,
        id: &str,
        digest: Digest,
    ) -> Result<HostedTurnReservation> {
        let state = self.snapshot(actor)?;
        let mut control = state
            .controls
            .iter()
            .find(|row| row.actor == *actor && row.id == id)
            .filter(|row| row.worker == *worker)
            .cloned()
            .ok_or(FleetError::Denied)?;
        if control.digest != digest {
            return Err(FleetError::Conflict);
        }
        let row = state
            .hosted_turns
            .iter()
            .find(|row| row.actor == *actor && row.id == id)
            .ok_or(FleetError::Denied)?;
        self.require_adopted_worker(worker, control.worker_epoch)?;
        if !state.contains_route(&row.route) {
            return Err(FleetError::Stale);
        }
        control.hub = self.active()?.clone();
        Ok(HostedTurnReservation {
            control,
            route: row.route.clone(),
            expires_at: row.expires_at,
        })
    }
}

impl WorkerJournal {
    pub(super) fn hosted_turns_valid(&self) -> bool {
        self.hosted_turns.len() <= self.accepted.len()
            && !duplicate(self.hosted_turns.iter().map(|row| (&row.actor, &row.id)))
            && self
                .hosted_turns
                .iter()
                .all(|row| self.accepted(&row.actor, &row.id).is_some())
    }

    pub fn hosted_turn_result(
        &self,
        actor: &Member,
        id: &str,
        digest: Digest,
    ) -> Result<Option<FleetTurnReceipt>> {
        self.active_hub()?;
        self.read_hosted_turn_result(actor, id, digest)
    }

    pub(in crate::fleet) fn read_hosted_turn_result(
        &self,
        actor: &Member,
        id: &str,
        digest: Digest,
    ) -> Result<Option<FleetTurnReceipt>> {
        if self.retired {
            return Err(FleetError::Withdrawn);
        }
        let Some(control) = self.accepted(actor, id) else {
            return Ok(None);
        };
        if control.digest != digest {
            return Err(FleetError::Conflict);
        }
        self.hosted_turns
            .iter()
            .find(|row| row.actor == *actor && row.id == id)
            .map(|row| Some(row.result.clone()))
            .ok_or(FleetError::Conflict)
    }

    /// `Ok(Ok(()))` is the only one-use handoff to the actual SessionHost.
    pub fn accept_hosted_turn(
        &mut self,
        hub: &PeerBinding,
        reservation: &HostedTurnReservation,
        allowed: bool,
    ) -> Result<std::result::Result<(), FleetTurnReceipt>> {
        if !reservation.consistent() {
            return Err(FleetError::Invalid);
        }
        let control = &reservation.control;
        match self.accept(hub, control, allowed)? {
            Admission::New => {
                self.hosted_turns.push(HostedTurnResult {
                    actor: control.actor.clone(),
                    id: control.id.clone(),
                    result: FleetTurnReceipt::OutcomeUnknown,
                });
                Ok(Ok(()))
            }
            Admission::Existing => self
                .hosted_turn_result(&control.actor, &control.id, control.digest)?
                .map(Err)
                .ok_or(FleetError::Conflict),
        }
    }

    pub fn finish_hosted_turn(&mut self, control: &Control, result: SubmitResult) -> Result<()> {
        if !self
            .accepted(&control.actor, &control.id)
            .is_some_and(|row| row.same_input(control))
        {
            return Err(FleetError::Denied);
        }
        let stored = self
            .hosted_turns
            .iter_mut()
            .find(|row| row.actor == control.actor && row.id == control.id)
            .ok_or(FleetError::Denied)?;
        let result = FleetTurnReceipt::Recorded(result);
        if stored.result != FleetTurnReceipt::OutcomeUnknown && stored.result != result {
            return Err(FleetError::Conflict);
        }
        stored.result = result;
        Ok(())
    }
}
