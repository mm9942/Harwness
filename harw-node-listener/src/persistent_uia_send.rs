//! Order an admitted Assistant effect against withdrawal of its real carrier.

use std::sync::{Arc, OnceLock};

use harw_protocol::PortError;
use harw_session_host::{AssistantSendGate, ClientIdentity, HostError};
use harw_session_ws::dispatch::CarrierDecisionGate;
use tokio::sync::watch;

use crate::{ClientStreamScope, OnionIngress, identity::IdentityMapper};

/// Prepare the gate before hello. The driver of this same socket supplies its
/// actual carrier gate to the returned slot once it owns the socket. Until
/// then the send gate refuses every effect. The host orders human revocation
/// before invoking it, and holds membership and Assistant grants in the effect.
pub(super) fn gate(
    ingress: &OnionIngress,
    identity: ClientIdentity,
    mapper: Arc<dyn IdentityMapper>,
    scope: Arc<ClientStreamScope>,
    revoked: watch::Receiver<bool>,
    identity_current: impl Fn(&dyn IdentityMapper, &ClientIdentity) -> bool + Send + Sync + 'static,
) -> Option<(AssistantSendGate, Arc<OnceLock<CarrierDecisionGate>>)> {
    let publication = scope.onion.as_ref()?.publication().clone();
    if !ingress.is_client()
        || !publication.same_launch(ingress.publication())
        || publication.with_live(|| ()).is_none()
    {
        return None;
    }
    let carrier = Arc::new(OnceLock::<CarrierDecisionGate>::new());
    let socket = Arc::clone(&carrier);
    let ordered: AssistantSendGate = Arc::new(move |effect| {
        let carrier = socket.get().ok_or(HostError::Revoked)?;
        let mut effect = Some(effect);
        let mut outcome = None;
        // Match the existing DoD order: carrier, connection, human policy,
        // managed generation and listener registration. Freeze the exact
        // physical publication last, before the host's scope-specific effect.
        carrier(&mut || {
            revoked.has_changed().map_err(|_| PortError::Revoked)?;
            let closed = revoked.borrow();
            if *closed {
                return Err(PortError::Revoked);
            }
            let result = mapper.with_human_policy(&mut || {
                if !identity_current(mapper.as_ref(), &identity) {
                    return Err(PortError::Revoked);
                }
                let effect = effect.take().ok_or(PortError::Revoked)?;
                outcome = Some(
                    scope
                        .with_live_mutation(|| publication.with_live(effect))
                        .flatten()
                        .ok_or(PortError::Revoked)?,
                );
                Ok(())
            });
            drop(closed);
            result
        })
        .map_err(|_| HostError::Revoked)?;
        outcome.ok_or(HostError::Revoked)?
    });
    Some((ordered, carrier))
}
