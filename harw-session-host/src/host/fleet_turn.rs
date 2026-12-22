//! Execute a fleet-reserved turn through the real authenticated SessionHost.

use std::num::NonZeroU64;

use harw_protocol::fleet_turn::{
    FleetTurnReceipt, FleetTurnReceiptRef, FleetTurnRequest, FleetWorkerPeer,
};
use harw_types::{AuthStrength, IngressSurface, PrincipalKind, TrustZone};

use crate::membership::VerifiedUserMembership;

use super::*;

pub type FleetTurnCurrent = Arc<dyn Fn() -> bool + Send + Sync>;

/// Trusted gateway composition for an existing owner. The host epoch comes
/// from the running `SessionHost`, alongside its actual hosted session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FleetTurnOwner {
    pub fleet: String,
    pub tenant: String,
    pub worker: FleetWorkerPeer,
    pub worker_epoch: NonZeroU64,
    pub instance: String,
    pub onion: String,
}

pub enum FleetTurnAdmission {
    Existing(FleetTurnReceipt),
    /// Proof of a durable once-only worker reservation, supplied only by the
    /// trusted mounted authority. Consumed on recording the owner outcome.
    Fresh(Box<dyn FleetTurnCompletion>),
}

pub trait FleetTurnCompletion: Send {
    fn can_submit(&self) -> bool;
    fn record(self: Box<Self>, result: SubmitResult) -> PortFuture<'static, FleetTurnReceipt>;
}

/// Exact current fleet authority. Transport identity and actual steering
/// checks remain in `HostConnection`, independently of this lookup.
pub trait FleetTurnAuthority: Send + Sync {
    fn accept<'a>(
        &'a self,
        member: VerifiedUserMembership,
        request: &'a FleetTurnRequest,
        current: FleetTurnCurrent,
    ) -> PortFuture<'a, FleetTurnAdmission>;

    fn read_receipt<'a>(
        &'a self,
        member: VerifiedUserMembership,
        prior: &'a FleetTurnReceiptRef,
        current: FleetTurnCurrent,
    ) -> PortFuture<'a, Option<FleetTurnReceipt>>;
}

pub(super) struct HostedFleetTurns {
    owner: FleetTurnOwner,
    authority: Arc<dyn FleetTurnAuthority>,
}

fn unavailable() -> HostError {
    HostError::Denied("fleet hosted turns unavailable".into())
}

impl SessionHost {
    /// Mount exactly one explicitly provisioned fleet worker on this host.
    ///
    /// # Errors
    /// A duplicate mount or unavailable authenticated membership resolver.
    pub fn install_fleet_turns(
        &self,
        owner: FleetTurnOwner,
        authority: Arc<dyn FleetTurnAuthority>,
    ) -> Result<(), HostError> {
        if self.inner.user_memberships.get().is_none() {
            return Err(unavailable());
        }
        self.inner
            .fleet_turns
            .set(HostedFleetTurns { owner, authority })
            .map_err(|_| unavailable())
    }

    /// Read an actual hosted slot for a placement observation. The fleet
    /// adapter checks current membership and its sealed node channel first.
    pub fn fleet_turn_owner(
        &self,
        tenant: &str,
        session: &SessionId,
    ) -> Result<(FleetTurnOwner, NonZeroU64), HostError> {
        let mount = self.inner.fleet_turns.get().ok_or_else(unavailable)?;
        if self.inner.is_draining() || mount.owner.tenant != tenant {
            return Err(unavailable());
        }
        if !self.inner.is_ordinary_session(session) {
            return Err(unavailable());
        }
        let slot = self.inner.slot(session)?;
        let state = slot.lock()?;
        if state.ephemeral
            || state.record.tenant.as_ref().map(TenantId::as_str) != Some(tenant)
            || state.record.state == HostedState::Closed
        {
            return Err(unavailable());
        }
        Ok((
            mount.owner.clone(),
            NonZeroU64::new(self.epoch()).ok_or_else(unavailable)?,
        ))
    }
}

impl HostConnection {
    /// Binds the exact sealed client Onion ingress before session hello.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    #[doc(hidden)]
    pub fn bind_fleet_turn_onion(&mut self, ingress: &harw_onion::AcceptedOnionIngress) {
        if ingress.is_client() && self.wire_minor.load(Ordering::Acquire) == 0 {
            self.fleet_turn_onion = Some(ingress.publication().locator().to_string());
        }
    }

    /// Preserve the provisioned Fleet owner address under a generation-managed
    /// publication. The listener binds the exact physical transport gate first.
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    #[doc(hidden)]
    pub fn bind_managed_fleet_turn_onion(
        &mut self,
        ingress: &harw_onion::AcceptedOnionIngress,
        logical: &harw_onion::OnionLocator,
    ) {
        if ingress.is_client()
            && self.wire_minor.load(Ordering::Acquire) == 0
            && self.transport_admission.is_some()
            && self.require_transport_admission().is_ok()
            && self
                .host
                .fleet_turns
                .get()
                .is_some_and(|mount| mount.owner.onion == logical.to_string())
        {
            self.fleet_turn_onion = Some(logical.to_string());
        }
    }

    pub(super) fn supports_fleet_turn(&self) -> bool {
        self.identity.zone == TrustZone::Remote
            && self.identity.strength == AuthStrength::MutualTls
            && self.identity.principal.kind() == PrincipalKind::Human
            && self.identity.principal.surface() == IngressSurface::Gateway
            && self.identity.device.is_some()
            && self.identity.authenticated_node.is_some()
            && self
                .identity
                .authenticated_key_fingerprint
                .is_some_and(|pin| pin != [0; 32])
            && self.identity.agent.is_none()
            && self.host.fleet_turns.get().is_some_and(|mount| {
                self.fleet_turn_onion.as_deref() == Some(mount.owner.onion.as_str())
                    && self.identity.tenant.as_ref().map(TenantId::as_str)
                        == Some(mount.owner.tenant.as_str())
            })
    }

    pub(super) async fn submit_fleet_turn_for(
        &self,
        request: FleetTurnRequest,
    ) -> Result<FleetTurnReceipt, HostError> {
        if !self.fleet_turn_negotiated.load(Ordering::Acquire)
            || !self.supports_fleet_turn()
            || request.payload_digest().is_none()
        {
            return Err(unavailable());
        }
        let mount = self.host.fleet_turns.get().ok_or_else(unavailable)?;
        let route = &request.route;
        if route.fleet != mount.owner.fleet
            || route.tenant != mount.owner.tenant
            || route.worker != mount.owner.worker
            || route.worker_epoch != mount.owner.worker_epoch
            || route.instance != mount.owner.instance
            || route.owner_epoch.get() != self.host.epoch
            || route.onion != mount.owner.onion
            || self.host.is_draining()
        {
            return Err(unavailable());
        }
        self.admitted_slot(&route.session, Need::Steer)?;
        let member = self
            .authenticated_membership()
            .await?
            .ok_or_else(unavailable)?;
        let current = self.fleet_current()?;
        let completion = match mount
            .authority
            .accept(member.clone(), &request, current.clone())
            .await
            .map_err(|error| HostError::Denied(error.to_string()))?
        {
            FleetTurnAdmission::Existing(receipt) if current() => return Ok(receipt),
            FleetTurnAdmission::Existing(_) => return Err(HostError::Revoked),
            FleetTurnAdmission::Fresh(completion) => completion,
        };
        if self.authenticated_membership().await?.as_ref() != Some(&member)
            || !current()
            || !completion.can_submit()
        {
            // The durable reservation remains uncertain and cannot re-submit.
            return Err(HostError::Revoked);
        }
        let mut message = blake3::Hasher::new_derive_key("harw/fleet-hosted-message/v1");
        message.update(&member.key_fingerprint);
        message.update(&member.issued_revision.to_be_bytes());
        message.update(request.id.as_bytes());
        let (result, run) = self.submit_sync(SubmitParams {
            session_id: request.route.session,
            text: request.text,
            expect_head: request.expect_head,
            client_msg_id: message.finalize().to_hex().to_string(),
            force: false,
            images: Vec::new(),
            files: Vec::new(),
            rewind_before: None,
        })?;
        if let Some(slot) = run {
            pump(Arc::clone(&self.host), slot);
        }
        let receipt = completion
            .record(result)
            .await
            .unwrap_or(FleetTurnReceipt::OutcomeUnknown);
        if !current() {
            return Err(HostError::Revoked);
        }
        Ok(receipt)
    }

    pub(super) async fn read_fleet_turn_receipt(
        &self,
        prior: FleetTurnReceiptRef,
    ) -> Result<FleetTurnReceipt, HostError> {
        if !self.fleet_turn_negotiated.load(Ordering::Acquire) || !self.supports_fleet_turn() {
            return Err(unavailable());
        }
        let mount = self.host.fleet_turns.get().ok_or_else(unavailable)?;
        if prior.fleet != mount.owner.fleet
            || prior.tenant != mount.owner.tenant
            || prior.worker != mount.owner.worker
            || prior.worker_epoch != mount.owner.worker_epoch
            || prior.id.is_empty()
            || prior.id.len() > 64
            || prior.digest == [0; 32]
        {
            return Err(unavailable());
        }
        let member = self
            .authenticated_membership()
            .await?
            .ok_or_else(unavailable)?;
        let current = self.fleet_current()?;
        let result = mount
            .authority
            .read_receipt(member, &prior, current.clone())
            .await
            .map_err(|error| HostError::Denied(error.to_string()))?;
        if !current() {
            return Err(HostError::Revoked);
        }
        result.ok_or(HostError::NotFound)
    }

    fn fleet_current(&self) -> Result<FleetTurnCurrent, HostError> {
        let host = Arc::downgrade(&self.host);
        let identity = self.identity.clone();
        let transport = self.transport_admission.clone().ok_or_else(unavailable)?;
        Ok(Arc::new(move || {
            transport()
                && host
                    .upgrade()
                    .is_some_and(|host| !host.is_draining() && !host.is_revoked(&identity))
        }))
    }
}
