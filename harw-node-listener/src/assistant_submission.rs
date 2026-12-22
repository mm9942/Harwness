//! Runtime-injected turn composition and single-use history proof custody.

use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantCycleOffer, AssistantCycleStartReply, AssistantInstanceRef,
        AssistantOwnerWorkReference, AssistantSubmitOutcome, AssistantSubmitProof,
        AssistantSubmitRequest,
    },
};
use harw_session_host::{AssistantDeliveryGuard, AssistantSubmitHorizon, HostConnection};
use harw_types::ContentDigest;

const PROOF_TTL: Duration = Duration::from_secs(5 * 60);

/// Trusted local composition for one explicitly submitted turn. The listener
/// passes only the authenticated connection and a consumed history proof
/// from that carrier. A completed outcome requires verified durable messages.
pub trait PersonalUiaSubmitPort: Send + Sync {
    fn submit(
        &self,
        connection: Arc<HostConnection>,
        horizon: AssistantSubmitHorizon,
        request: AssistantSubmitRequest,
    ) -> PortFuture<'_, AssistantSubmitOutcome>;

    /// A turn composer alone does not authorize the dedicated cycle carrier.
    fn cycle_start_available(&self) -> bool {
        false
    }

    /// Check the current Owner, grants, receipt and independent local approval.
    fn cycle_preview(
        &self,
        _connection: Arc<HostConnection>,
        _source: AssistantOwnerWorkReference,
    ) -> PortFuture<'_, (AssistantCycleOffer, AssistantDeliveryGuard)> {
        Box::pin(async { Err(PortError::Revoked) })
    }

    /// Reauthorize at commit and return a fresh guard for this exact reply.
    /// The listener has consumed the single-use proof before calling this port.
    fn cycle_start(
        &self,
        _connection: Arc<HostConnection>,
        _offer: AssistantCycleOffer,
    ) -> PortFuture<'_, (AssistantCycleStartReply, AssistantDeliveryGuard)> {
        Box::pin(async { Err(PortError::Revoked) })
    }
}

pub(super) struct Mount {
    pub port: Arc<dyn PersonalUiaSubmitPort>,
}

#[derive(Default)]
pub(super) struct SubmitProofSlot {
    current: Mutex<Option<PendingSubmit>>,
}

struct PendingSubmit {
    proof: AssistantSubmitProof,
    instance: AssistantInstanceRef,
    config_revision: NonZeroU64,
    horizon: AssistantSubmitHorizon,
    issued_at: Instant,
}

impl SubmitProofSlot {
    pub(super) fn invalidate(&self) {
        if let Ok(mut current) = self.current.lock() {
            current.take();
        }
    }

    pub(super) fn issue(
        &self,
        instance: AssistantInstanceRef,
        config_revision: NonZeroU64,
        horizon: AssistantSubmitHorizon,
    ) -> Result<AssistantSubmitProof, PortError> {
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| unavailable())?;
        let proof = AssistantSubmitProof::from_opaque_digest(ContentDigest::of(&nonce));
        let current = PendingSubmit {
            proof,
            instance,
            config_revision,
            horizon,
            issued_at: Instant::now(),
        };
        *self.current.lock().map_err(|_| unavailable())? = Some(current);
        Ok(proof)
    }

    pub(super) fn consume(
        &self,
        request: &AssistantSubmitRequest,
    ) -> Result<AssistantSubmitHorizon, PortError> {
        let mut current = self.current.lock().map_err(|_| unavailable())?;
        let pending = current.as_ref().ok_or(PortError::Revoked)?;
        if pending.issued_at.elapsed() >= PROOF_TTL {
            current.take();
            return Err(PortError::Revoked);
        }
        if pending.proof != request.proof
            || pending.instance.key.instance_id != request.instance_id
            || pending.config_revision != request.config_revision
        {
            return Err(PortError::Revoked);
        }
        current
            .take()
            .map(|pending| pending.horizon)
            .ok_or(PortError::Revoked)
    }
}

fn unavailable() -> PortError {
    PortError::Transport("Assistant submit proof unavailable".into())
}
