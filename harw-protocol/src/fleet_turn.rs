//! Text turn dispatch to an already hosted session selected by a fleet.

use std::num::NonZeroU64;

use harw_types::SessionId;
use serde::{Deserialize, Serialize};

use crate::session_wire::{Cursor, SubmitResult};

pub const METHOD: &str = "turn.submit_fleet_v1";
pub const RECEIPT_METHOD: &str = "turn.fleet_receipt_v1";
pub const FEATURE: &str = "fleet_hosted_turn_v1";
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Fleet-service address. The session endpoint may have a separate Onion
/// publication, but must authenticate the same exact worker node/key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetWorkerPeer {
    pub node: String,
    pub fingerprint: [u8; 32],
    pub onion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTurnRoute {
    pub fleet: String,
    pub tenant: String,
    pub worker: FleetWorkerPeer,
    pub worker_epoch: NonZeroU64,
    pub session: SessionId,
    pub instance: String,
    pub owner_epoch: NonZeroU64,
    pub generation: NonZeroU64,
    pub onion: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTurnRequest {
    pub route: FleetTurnRoute,
    pub id: String,
    pub text: String,
    pub expect_head: Cursor,
}

impl FleetTurnRequest {
    /// Keep this immutable reference before sending. It addresses the
    /// recorded outcome even when the owner process's boot epoch changes.
    pub fn receipt_ref(&self) -> Option<FleetTurnReceiptRef> {
        Some(FleetTurnReceiptRef {
            fleet: self.route.fleet.clone(),
            tenant: self.route.tenant.clone(),
            worker: self.route.worker.clone(),
            worker_epoch: self.route.worker_epoch,
            id: self.id.clone(),
            digest: self.payload_digest()?,
        })
    }
    /// Commits exact source, operation, CAS cursor and text. The hub receives
    /// only this digest and routing coordinates. Neither is authorization.
    pub fn payload_digest(&self) -> Option<[u8; 32]> {
        let route = &self.route;
        let coordinates = [
            route.fleet.as_str(),
            route.tenant.as_str(),
            route.worker.node.as_str(),
            route.worker.onion.as_str(),
            route.session.as_str(),
            route.instance.as_str(),
            route.onion.as_str(),
        ];
        if self.text.trim().is_empty()
            || self.text.len() > MAX_TEXT_BYTES
            || self.expect_head.live != 0
            || route.worker.fingerprint == [0; 32]
            || coordinates.iter().any(|field| {
                field.is_empty()
                    || field.len() > 255
                    || field
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
            })
            || self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        let payload = serde_json::to_vec(self).ok()?;
        let mut digest = blake3::Hasher::new_derive_key("harw/fleet-hosted-turn/v1");
        digest.update(&payload);
        Some(*digest.finalize().as_bytes())
    }
}

/// A separate read-only selector. It supplies no placement or execution
/// authority, and can never be passed to the owner-side submit method.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetTurnReceiptRef {
    pub fleet: String,
    pub tenant: String,
    pub worker: FleetWorkerPeer,
    pub worker_epoch: NonZeroU64,
    pub id: String,
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FleetTurnReceipt {
    /// Original admission outcome. Accepted means queued at the existing
    /// SessionHost, whose turn/transcript frames report actual execution.
    Recorded(SubmitResult),
    /// Durable ownership exists and result persistence is uncertain. This ID
    /// can only query its existing result, even if a caller lost its reply.
    OutcomeUnknown,
}
