use harw_cloud_gateway::fleet::{
    HostedTurnReservation, PeerBinding,
    wire::{
        HOSTED_TURN_PLACEMENT_PATH, HOSTED_TURN_RESERVE_PATH, HostedTurnPlacementRequest,
        HostedTurnReserveRequest,
    },
};
use harw_protocol::{
    Cursor, SessionPort,
    fleet_turn::{self, FleetTurnReceiptRef, FleetTurnRequest, FleetTurnRoute},
    session_port::PortError,
    session_wire::SubmitResult,
};
use harw_session_remote::{ConnectOptions, RemotePort, RoutePolicy};
use serde::{Deserialize, Serialize};

use super::{
    ActorPin, FleetClient, FleetError, FleetOperationId, FleetReceiptReader, FleetWorker, Result,
    canonical_onion, fingerprint, require_pin, valid_label,
};
use crate::{ConnectionProfile, SessionId};

const MAX_RECEIPT_BYTES: usize = 8 * 1024;

/// Maximum number of UTF-8 bytes accepted in a hosted turn's input.
pub const MAX_HOSTED_TURN_TEXT_BYTES: usize = fleet_turn::MAX_TEXT_BYTES;

/// One exact hosted session selected under a Worker's original placement.
#[derive(Clone, Debug)]
pub struct FleetPlacement {
    worker: FleetWorker,
    route: FleetTurnRoute,
}

impl FleetPlacement {
    /// The hosted session on this selected Worker.
    #[must_use]
    pub fn session_id(&self) -> SessionId {
        SessionId::from_core(&self.route.session)
    }

    /// The exact Worker serving this placement.
    #[must_use]
    pub fn worker(&self) -> &FleetWorker {
        &self.worker
    }

    /// Placement generation independent of the transcript cursor.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.route.generation.get()
    }
}

/// A durable transcript position used as the hosted turn's compare-and-set fence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FleetTranscriptHead {
    /// Transcript generation.
    pub generation: u32,
    /// Last durable sequence in this generation.
    pub durable: u64,
}

impl FleetTranscriptHead {
    fn from_wire(cursor: Cursor) -> Self {
        Self {
            generation: cursor.generation,
            durable: cursor.durable,
        }
    }
}

/// Original admission result from the actual SessionHost.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FleetTurnOutcome {
    /// Queued on the Worker. Execution follows the session's transcript.
    Accepted {
        /// Queue position, with zero meaning immediately runnable.
        position: u32,
    },
    /// The transcript has advanced beyond the requested fence.
    Stale {
        /// Current durable transcript position.
        head: FleetTranscriptHead,
    },
    /// The SessionHost queue is full.
    QueueFull,
    /// The SessionHost refused the original admission.
    Denied,
    /// The original outcome cannot currently be recovered.
    OutcomeUnknown,
}

impl FleetTurnOutcome {
    fn from_wire(receipt: fleet_turn::FleetTurnReceipt) -> Self {
        use fleet_turn::FleetTurnReceipt as WireReceipt;
        match receipt {
            WireReceipt::Recorded(SubmitResult::Accepted { position }) => {
                Self::Accepted { position }
            }
            WireReceipt::Recorded(SubmitResult::Stale { head }) => Self::Stale {
                head: FleetTranscriptHead::from_wire(head),
            },
            WireReceipt::Recorded(SubmitResult::QueueFull) => Self::QueueFull,
            WireReceipt::Recorded(SubmitResult::Denied { .. }) => Self::Denied,
            WireReceipt::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptFields {
    version: u8,
    actor: ActorPin,
    service_onion: String,
    original: FleetTurnReceiptRef,
}

/// Read-only selector for an exact hosted-turn operation and original caller.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetTurnReceipt(ReceiptFields);

impl FleetTurnReceipt {
    /// Encodes the original receipt selector for local persistence.
    pub fn token(&self) -> Result<String> {
        serde_json::to_string(&self.0).map_err(|_| FleetError::Invalid)
    }

    /// Imports a bounded versioned receipt selector. Actual lookup still
    /// requires this enrolled caller and the original Worker.
    pub fn parse(token: &str) -> Result<Self> {
        if token.len() > MAX_RECEIPT_BYTES {
            return Err(FleetError::Invalid);
        }
        let fields: ReceiptFields = serde_json::from_str(token).map_err(|_| FleetError::Invalid)?;
        if fields.version != 1
            || !valid_label(&fields.actor.node)
            || fields.actor.fingerprint == [0; 32]
            || !valid_label(&fields.original.fleet)
            || !valid_label(&fields.original.tenant)
            || fields.original.digest == [0; 32]
            || !PeerBinding::from(&fields.original.worker).valid()
        {
            return Err(FleetError::Invalid);
        }
        FleetOperationId::new(&fields.original.id)?;
        canonical_onion(&fields.service_onion)?;
        canonical_onion(&fields.original.worker.onion)?;
        Ok(Self(fields))
    }

    /// The original caller's operation identifier.
    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.0.original.id
    }

    fn require_source(&self, actor: &ActorPin, profile: &ConnectionProfile) -> Result<()> {
        let original = &self.0.original;
        if &self.0.actor != actor
            || profile.node_id() != original.worker.node
            || fingerprint(profile.public_key())? != original.worker.fingerprint
            || profile.onion_address().as_ref() != Some(&self.0.service_onion)
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(())
    }
}

/// A single-use hosted-turn intent. Save its receipt before submitting.
pub struct FleetHostedTurn {
    placement: FleetPlacement,
    request: FleetTurnRequest,
    receipt: FleetTurnReceipt,
    attempted: bool,
}

impl FleetHostedTurn {
    /// The receipt selector that survives a lost submission reply.
    #[must_use]
    pub fn receipt(&self) -> &FleetTurnReceipt {
        &self.receipt
    }
}

impl FleetClient {
    /// Resolves one session on the exact selected Worker. The Hub cannot retarget
    /// this request to a different Worker or endpoint.
    pub async fn resolve_hosted_turn(
        &self,
        worker: &FleetWorker,
        session: &SessionId,
    ) -> Result<FleetPlacement> {
        self.require_worker(worker)?;
        let route: FleetTurnRoute = self
            .call(
                HOSTED_TURN_PLACEMENT_PATH,
                &HostedTurnPlacementRequest {
                    worker: worker.profile.control.clone(),
                    session: session
                        .to_core()
                        .map_err(|_| FleetError::Invalid)?
                        .as_str()
                        .to_owned(),
                },
                false,
            )
            .await?;
        self.require_worker(worker)?;
        if route.fleet != worker.scope.fleet
            || PeerBinding::from(&route.worker) != worker.profile.control
            || route.worker_epoch != worker.epoch
            || worker.profile.service.onion_address().as_ref() != Some(&route.onion)
            || route.session.as_str() != session.as_str()
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(FleetPlacement {
            worker: worker.clone(),
            route,
        })
    }

    /// Binds the exact placement, text, durable head and stable operation ID.
    pub fn prepare_hosted_turn(
        &self,
        placement: &FleetPlacement,
        id: FleetOperationId,
        text: String,
        expected_head: FleetTranscriptHead,
    ) -> Result<FleetHostedTurn> {
        self.require_worker(&placement.worker)?;
        let request = FleetTurnRequest {
            route: placement.route.clone(),
            id: id.0,
            text,
            expect_head: Cursor {
                generation: expected_head.generation,
                durable: expected_head.durable,
                live: 0,
            },
        };
        let original = request.receipt_ref().ok_or(FleetError::Invalid)?;
        if original.digest == [0; 32] {
            return Err(FleetError::Invalid);
        }
        let receipt = FleetTurnReceipt(ReceiptFields {
            version: 1,
            actor: self.actor.clone(),
            service_onion: request.route.onion.clone(),
            original,
        });
        Ok(FleetHostedTurn {
            placement: placement.clone(),
            request,
            receipt,
            attempted: false,
        })
    }

    /// Reserves the original digest at the Hub and submits once on the selected
    /// Worker's independently admitted session channel. A cancelled call
    /// consumes the intent. Use read-only lookup after an uncertain submission.
    pub async fn submit_hosted_turn(&self, turn: &mut FleetHostedTurn) -> Result<FleetTurnOutcome> {
        let worker = &turn.placement.worker;
        self.require_worker(worker)?;
        if std::mem::replace(&mut turn.attempted, true) {
            return Err(FleetError::Expired);
        }
        let port = open_turn(self, &worker.profile.service).await?;
        self.require_worker(worker)?;
        let digest = turn.receipt.0.original.digest;
        let reserved: HostedTurnReservation = self
            .call_checked(
                HOSTED_TURN_RESERVE_PATH,
                &HostedTurnReserveRequest {
                    route: turn.request.route.clone(),
                    id: turn.request.id.clone(),
                    digest,
                },
                true,
                || self.require_worker(worker).is_ok(),
            )
            .await?;
        worker.scope.verify_reservation(
            &reserved.control,
            &worker.hub,
            &worker.profile.control,
            worker.epoch,
            &turn.request.route.tenant,
            &turn.request.id,
            digest,
        )?;
        if reserved.route != turn.request.route {
            return Err(FleetError::ForeignSource);
        }
        self.require_worker(worker)?;
        let reply = port.submit_fleet_turn(turn.request.clone()).await;
        self.require_worker(worker)
            .map_err(|_| FleetError::OutcomeUnknown)?;
        reply
            .map(FleetTurnOutcome::from_wire)
            .map_err(|error| match error {
                PortError::Denied(_) | PortError::Revoked => FleetError::Denied,
                _ => FleetError::OutcomeUnknown,
            })
    }
}

impl FleetReceiptReader {
    /// Reads the original outcome on a newly authenticated Worker channel.
    /// This works after the Hub or the Worker's host process has changed.
    pub async fn hosted_turn(
        &self,
        profile: &ConnectionProfile,
        receipt: &FleetTurnReceipt,
    ) -> Result<FleetTurnOutcome> {
        let actor = ActorPin::from_context(&self.context)?;
        receipt.require_source(&actor, profile)?;
        require_pin(&self.context, &self.trust, profile)?;
        let port = turn_port(&self.context, profile, self.worker_routes.get(profile)).await?;
        require_pin(&self.context, &self.trust, profile)?;
        let reply = port.fleet_turn_receipt(receipt.0.original.clone()).await;
        require_pin(&self.context, &self.trust, profile)?;
        reply
            .map(FleetTurnOutcome::from_wire)
            .map_err(|error| match error {
                PortError::Denied(_) | PortError::Revoked => FleetError::Denied,
                PortError::NotFound => FleetError::NotFound,
                _ => FleetError::Unavailable,
            })
    }
}

async fn open_turn(client: &FleetClient, profile: &ConnectionProfile) -> Result<RemotePort> {
    require_pin(&client.context, &client.trust, profile)?;
    turn_port(&client.context, profile, client.worker_routes.get(profile)).await
}

async fn turn_port(
    context: &crate::NodeContext,
    profile: &ConnectionProfile,
    managed: Option<&std::sync::Arc<harw_session_remote::rollover::MountedRollover>>,
) -> Result<RemotePort> {
    let mut options = ConnectOptions::new("fleet hosted turn");
    options.features.push(fleet_turn::FEATURE.into());
    if let Some(owner) = managed {
        let cancellation = harw_session_remote::ConnectCancellation::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        owner
            .synchronize_before(deadline, &cancellation)
            .await
            .map_err(managed_failure)?;
        let connection = owner
            .acquire_channel(
                harw_protocol::channel::ClientChannel::Session,
                b"sdk-fleet-hosted-turn",
                options,
                deadline,
                &cancellation,
            )
            .await
            .map_err(managed_failure)?;
        return Ok(RemotePort::from_rollover_session(connection, owner.clone()));
    }
    let (connection, _) = Box::pin(context.connect(profile, RoutePolicy::OnionOnly, options))
        .await
        .map_err(|_| FleetError::Unavailable)?;
    Ok(RemotePort::new(connection))
}

fn managed_failure(error: harw_session_remote::rollover::RolloverError) -> FleetError {
    match error {
        harw_session_remote::rollover::RolloverError::Scope => FleetError::Denied,
        _ => FleetError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::fleet_turn::FleetWorkerPeer;
    use std::num::NonZeroU64;

    const ROUTE: &str = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443";

    #[test]
    fn original_receipt_rejects_another_enrolled_caller_or_key() {
        let profile_for = |key: &str| {
            ConnectionProfile::from_json(
                &serde_json::json!({
                    "version": 1,
                    "label": "test",
                    "server_node_id": "worker-test",
                    "server_public_key_hex": key.repeat(1952),
                    "onion": ROUTE,
                })
                .to_string(),
            )
            .unwrap()
        };
        let profile = profile_for("01");
        let actor = ActorPin {
            node: "device".into(),
            fingerprint: [2; 32],
        };
        let original = FleetTurnReceipt(ReceiptFields {
            version: 1,
            actor: actor.clone(),
            service_onion: ROUTE.into(),
            original: FleetTurnReceiptRef {
                fleet: "test-fleet".into(),
                tenant: "test-tenant".into(),
                worker: FleetWorkerPeer {
                    node: profile.node_id().into(),
                    fingerprint: fingerprint(profile.public_key()).unwrap(),
                    onion: ROUTE.into(),
                },
                worker_epoch: NonZeroU64::MIN,
                id: "original-op".into(),
                digest: [3; 32],
            },
        });
        let saved = FleetTurnReceipt::parse(&original.token().unwrap()).unwrap();
        assert_eq!(saved, original);
        assert_eq!(saved.require_source(&actor, &profile), Ok(()));
        assert_eq!(
            saved.require_source(
                &ActorPin {
                    fingerprint: [4; 32],
                    ..actor.clone()
                },
                &profile
            ),
            Err(FleetError::ForeignSource)
        );
        assert_eq!(
            saved.require_source(&actor, &profile_for("02")),
            Err(FleetError::ForeignSource)
        );
    }
}
