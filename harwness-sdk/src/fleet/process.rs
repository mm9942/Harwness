use std::time::{Duration, Instant};

use harw_cloud_gateway::fleet::{PeerBinding, ProcessReservation, wire::PROCESS_RESERVE_PATH};
use harw_protocol::fleet_process::ProcessOffer;

use super::{
    FleetClient, FleetError, FleetOperationId, FleetReceiptReader, FleetWorker, Result, require_pin,
};
use crate::{
    ConnectionProfile, OperatorCommandConnection, OperatorCommandError, OperatorCommandEvent,
    OperatorCommandProfile, OperatorCommandReceipt, OperatorCommandStatus,
};

// Measured from before the Worker creates its offer. The Worker's own lease
// and actual C1 grant remain authoritative at the execution fence.
const OFFER_LIMIT: Duration = Duration::from_secs(60);

/// One fixed process on a dedicated, independently admitted C1 channel.
pub struct FleetProcess {
    worker: FleetWorker,
    connection: OperatorCommandConnection,
    offer: Option<ProcessOffer>,
    receipt: OperatorCommandReceipt,
    profile: OperatorCommandProfile,
    digest: [u8; 32],
    deadline: Instant,
}

impl FleetProcess {
    /// The original C1 receipt. Persist it before committing the process.
    #[must_use]
    pub fn receipt(&self) -> &OperatorCommandReceipt {
        &self.receipt
    }

    /// The exact profile negotiated on this offer's original C1 channel.
    #[must_use]
    pub fn profile(&self) -> &OperatorCommandProfile {
        &self.profile
    }

    /// The original C1 command receipt digest.
    #[must_use]
    pub fn command_digest(&self) -> [u8; 32] {
        self.digest
    }

    /// Whether this operation has output on its original command channel.
    #[must_use]
    pub fn is_streaming(&self) -> bool {
        self.connection.is_streaming()
    }

    fn take_offer(&mut self, now: Instant) -> Result<ProcessOffer> {
        let offer = self.offer.take().ok_or(FleetError::Expired)?;
        if now >= self.deadline {
            return Err(FleetError::Expired);
        }
        Ok(offer)
    }
}

impl FleetClient {
    /// Obtains a short-lived offer for a currently granted fixed C1 profile.
    /// The selected Worker supplies the account, working directory and exact
    /// argument vector. Store the returned receipt before committing.
    pub async fn prepare_process(
        &self,
        worker: &FleetWorker,
        profile: &str,
        id: FleetOperationId,
    ) -> Result<FleetProcess> {
        self.require_worker(worker)?;
        let command = self
            .context
            .operator_commands(&worker.profile.service)
            .map_err(|_| FleetError::Denied)?;
        let mut connection = Box::pin(command.connect())
            .await
            .map_err(|_| FleetError::Unavailable)?;
        self.require_worker(worker)?;
        let profile = connection
            .profiles()
            .iter()
            .find(|row| row.id == profile)
            .cloned()
            .ok_or(FleetError::Denied)?;
        let deadline = Instant::now() + OFFER_LIMIT;
        let (offer, receipt) = connection
            .fleet_offer(&profile.id, id.0)
            .await
            .map_err(|error| map_command_error(error, false))?;
        let route = &offer.placement;
        if route.fleet != worker.scope.fleet
            || PeerBinding::from(&route.worker) != worker.profile.control
            || route.worker_epoch != worker.epoch
            || worker.profile.service.onion_address().as_ref() != Some(&route.owner_onion)
        {
            return Err(FleetError::ForeignSource);
        }
        self.require_worker(worker)?;
        if Instant::now() >= deadline {
            return Err(FleetError::Expired);
        }
        let digest = route.receipt.digest;
        Ok(FleetProcess {
            worker: worker.clone(),
            connection,
            offer: Some(offer),
            receipt,
            profile,
            digest,
            deadline,
        })
    }

    /// Reserves the exact fixed offer and commits once on its original C1
    /// channel. On an uncertain result, query the original receipt.
    pub async fn commit_process(
        &self,
        process: &mut FleetProcess,
    ) -> Result<OperatorCommandStatus> {
        self.require_worker(&process.worker)?;
        let offer = process.take_offer(Instant::now())?;
        let worker = &process.worker;
        let route = &offer.placement;
        let digest = route.digest().map_err(|_| FleetError::Invalid)?;
        let reservation: ProcessReservation = self
            .call_checked(PROCESS_RESERVE_PATH, &offer, true, || {
                Instant::now() < process.deadline && self.require_worker(worker).is_ok()
            })
            .await?;
        worker.scope.verify_reservation(
            &reservation.control,
            &worker.hub,
            &worker.profile.control,
            worker.epoch,
            &route.tenant,
            &route.receipt.request_id,
            digest,
        )?;
        self.require_worker(worker)?;
        if Instant::now() >= process.deadline {
            return Err(FleetError::Expired);
        }
        let status = process.connection.fleet_commit(&offer).await;
        self.require_worker(worker)
            .map_err(|_| FleetError::OutcomeUnknown)?;
        status.map_err(|error| map_command_error(error, true))
    }

    /// Receives C1 output or final status for the original process attempt.
    pub async fn next_process_event(
        &self,
        process: &mut FleetProcess,
    ) -> Result<OperatorCommandEvent> {
        self.require_worker(&process.worker)?;
        let event = process.connection.next_event().await;
        self.require_worker(&process.worker)?;
        event.map_err(|error| map_command_error(error, true))
    }
}

impl FleetReceiptReader {
    /// Queries the original C1 receipt through the independently admitted
    /// Worker command service, without making a new Fleet operation.
    pub async fn process(
        &self,
        profile: &ConnectionProfile,
        receipt: &OperatorCommandReceipt,
    ) -> Result<OperatorCommandStatus> {
        require_pin(&self.context, &self.trust, profile)?;
        let client = self
            .context
            .operator_commands(profile)
            .map_err(|_| FleetError::Denied)?;
        client
            .validate_receipt(receipt)
            .map_err(|error| map_command_error(error, false))?;
        let mut connection = Box::pin(client.connect())
            .await
            .map_err(|_| FleetError::Unavailable)?;
        require_pin(&self.context, &self.trust, profile)?;
        let status = connection.status(receipt).await;
        require_pin(&self.context, &self.trust, profile)?;
        status.map_err(|error| map_command_error(error, false))
    }
}

fn map_command_error(error: OperatorCommandError, mutation: bool) -> FleetError {
    use OperatorCommandError as E;
    match error {
        E::Denied | E::StreamDenied => FleetError::Denied,
        E::ForeignSource => FleetError::ForeignSource,
        E::Conflict => FleetError::Conflict,
        E::Busy => FleetError::Capacity,
        E::Invalid => FleetError::Invalid,
        E::NotFound if !mutation => FleetError::NotFound,
        E::OutcomeUnknown => FleetError::OutcomeUnknown,
        _ if mutation => FleetError::OutcomeUnknown,
        _ => FleetError::Unavailable,
    }
}
