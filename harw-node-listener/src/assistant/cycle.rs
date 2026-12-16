//! One short-lived, explicitly confirmed cycle per authenticated Assistant carrier.

use std::{
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};

use harw_protocol::{
    PortError,
    uia::{AssistantCycleOffer, AssistantCyclePreview, AssistantOwnerWorkReference},
};
use harw_session_host::{AssistantDeliveryGuard, ClientIdentity};
use harw_session_ws::response_guard::{PrivateResponse, PrivateResponseGuard};
use harw_types::{ContentDigest, PermissionTier, PrincipalKind};
use tokio::time::Instant;

const PROOF_TTL: Duration = Duration::from_secs(120);

pub(super) fn eligible(identity: &ClientIdentity) -> bool {
    identity.agent.is_none()
        && identity.principal.kind() == PrincipalKind::Human
        && identity.principal.tier() == PermissionTier::Owner
        && identity.caps.observe
        && identity.caps.steer
        // The listener's enrolled identity carries the per-device opt-in.
        // Neither the client's hello nor a presentation can supply it.
        && identity.caps.approve
}

/// Only this reader holds a strong reference to its current visit. A delayed
/// lookup or writer for a replaced visit cannot repopulate the new slot.
#[derive(Default)]
pub(super) struct ProofSlot(Mutex<Option<Arc<OnceLock<Issued>>>>);

pub(super) struct Visit(Weak<OnceLock<Issued>>);

#[derive(Clone)]
struct Issued {
    preview: AssistantCyclePreview,
    issued_at: Instant,
}

impl ProofSlot {
    pub(super) fn begin(&self) -> Result<Visit, PortError> {
        let slot = Arc::new(OnceLock::new());
        let visit = Visit(Arc::downgrade(&slot));
        *self.0.lock().map_err(|_| PortError::Revoked)? = Some(slot);
        Ok(visit)
    }

    pub(super) fn consume(
        &self,
        preview: &AssistantCyclePreview,
    ) -> Result<AssistantCycleOffer, PortError> {
        // Take before checking anything. Even a failed or premature start
        // invalidates this visit and any preview still being prepared.
        let slot = self
            .0
            .lock()
            .map_err(|_| PortError::Revoked)?
            .take()
            .ok_or(PortError::Revoked)?;
        let issued = slot.get().ok_or(PortError::Revoked)?;
        if issued.issued_at.elapsed() >= PROOF_TTL || &issued.preview != preview {
            return Err(PortError::Revoked);
        }
        Ok(issued.preview.offer.clone())
    }
}

impl Issued {
    fn new(
        source: &AssistantOwnerWorkReference,
        offer: AssistantCycleOffer,
    ) -> Result<Self, PortError> {
        offer.validate_for(source).map_err(|_| PortError::Revoked)?;
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| PortError::Revoked)?;
        Ok(Self {
            preview: AssistantCyclePreview {
                offer,
                proof: ContentDigest::of(&nonce),
            },
            issued_at: Instant::now(),
        })
    }
}

impl Visit {
    pub(super) fn reply(
        self,
        source: &AssistantOwnerWorkReference,
        offer: AssistantCycleOffer,
        held: AssistantDeliveryGuard,
    ) -> Result<PrivateResponse<AssistantCyclePreview>, PortError> {
        let issued = Issued::new(source, offer)?;
        Ok(PrivateResponse {
            value: issued.preview.clone(),
            guard: PrivateResponseGuard::new_polling(move |transmit| {
                held.try_release(&mut || self.deliver(&issued, transmit))
            }),
        })
    }

    fn deliver(
        &self,
        issued: &Issued,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let slot = self.0.upgrade().ok_or(PortError::Revoked)?;
        if issued.issued_at.elapsed() >= PROOF_TTL {
            return Err(PortError::Revoked);
        }
        // Only a guarded socket poll can expose the proof. A later poll of
        // the same send cannot renew it or extend the original deadline.
        transmit()?;
        slot.get_or_init(|| issued.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests;
