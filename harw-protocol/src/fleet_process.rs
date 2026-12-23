//! Coordination for a fixed C1 profile already granted to the originating peer.

use std::future::Future;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;

use harw_types::{DeviceId, NodeId, TenantId};
use serde::{Deserialize, Serialize};

use crate::fleet_turn::FleetWorkerPeer;
use crate::operator_command::{ProfileInfo, Receipt, Refusal, valid_selector};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessPlacement {
    pub fleet: String,
    pub tenant: String,
    pub worker: FleetWorkerPeer,
    pub worker_epoch: NonZeroU64,
    pub owner_epoch: NonZeroU64,
    pub owner_instance: String,
    pub owner_onion: String,
    pub profile: String,
    pub account: String,
    /// Full fixed C1 profile fingerprint, including cwd and all argv bytes.
    pub profile_fingerprint: [u8; 32],
    pub receipt: Receipt,
}

impl ProcessPlacement {
    pub fn digest(&self) -> Result<[u8; 32], Refusal> {
        if self.worker.fingerprint == [0; 32]
            || self.profile_fingerprint == [0; 32]
            || !valid_selector(&self.profile)
            || !valid_selector(&self.account)
            || !self.receipt.is_valid()
            || self.receipt.digest == [0; 32]
            || [
                self.fleet.as_str(),
                self.tenant.as_str(),
                self.owner_instance.as_str(),
                self.owner_onion.as_str(),
                self.worker.node.as_str(),
                self.worker.onion.as_str(),
            ]
            .iter()
            .any(|field| {
                field.is_empty()
                    || field.len() > 255
                    || field
                        .chars()
                        .any(|ch| ch.is_control() || ch.is_whitespace())
            })
        {
            return Err(Refusal::Invalid);
        }
        let bytes = serde_json::to_vec(self).map_err(|_| Refusal::Invalid)?;
        Ok(blake3::derive_key("harw fleet fixed process v1", &bytes))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessOffer {
    pub placement: ProcessPlacement,
    /// Correlates the hub's observation with the live C1 socket. Requests
    /// must also authenticate the original peer and adopted hub.
    pub nonce: [u8; 32],
}

/// Actual verified fields from the dedicated C1 transport. Trusted in-process
/// adapters alone supply this value to the fleet authorization service.
pub struct C1Origin {
    pub tenant: TenantId,
    pub device: DeviceId,
    pub node: NodeId,
    pub fingerprint: [u8; 32],
}

pub type ProcessCurrent = Arc<dyn Fn() -> bool + Send + Sync>;
pub type ProcessFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, Refusal>> + Send + 'a>>;

pub trait ProcessAuthorizer: Send + Sync {
    fn offer(
        &self,
        origin: C1Origin,
        profile: ProfileInfo,
        receipt: Receipt,
        current: ProcessCurrent,
        ready: ProcessCurrent,
    ) -> ProcessFuture<'_, Box<dyn PreparedProcess>>;
}

pub trait PreparedProcess: Send + Sync {
    fn offer(&self) -> &ProcessOffer;
    /// Connection-bound liveness, including the selected Fleet role.
    fn current(&self) -> bool;
    fn admit(&self) -> ProcessFuture<'_, ProcessAdmission>;
}

pub enum ProcessAdmission {
    Existing,
    Fresh(Box<dyn ProcessEffect>),
}

/// Deny-only checks carried to both launcher decisions. The independent
/// Worker epoch lookup must run before taking command and grant locks.
/// The local policy check precedes the final grant-file read and the
/// monotonic deadline is cheap enough to check at the release write.
#[derive(Clone)]
pub struct ProcessRelease {
    pub preflight: ProcessCurrent,
    pub local: ProcessCurrent,
    pub deadline: std::time::Instant,
}

pub trait ProcessEffect: Send + Sync {
    fn current(&self) -> bool;
    /// Additional, deny-only predicate for both launcher stages. It owns
    /// neither the originating socket nor the C1 execution authority.
    fn release_checks(&self) -> ProcessRelease;
}
