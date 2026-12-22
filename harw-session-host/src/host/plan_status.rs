//! Read-only projection. Neither attachment nor observe confers a project grant.
//! The installed composition owns source selection and revocation. No caller
//! supplies an object id, a path or a desired project.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use harw_protocol::{
    PortError,
    plan_status::{PlanStatusReply, PlanStatusRequest},
};
use harw_types::{PrincipalKind, TrustZone};

use super::{
    ClientIdentity, HostConnection, HostError, HostedSessionRecord, SessionHost, SlotState,
};

impl crate::record::RecordStore {
    /// Validate one private, workspace-scoped desktop creator record without
    /// opening its transcript or returning any conversation data.
    ///
    /// # Errors
    /// Rejects missing or stale epochs, shared, imported and non-owner rows.
    pub fn local_plan_status_origin(
        &self,
        session: &harw_types::SessionId,
        owner: &ClientIdentity,
        host_epoch: u64,
    ) -> Result<(jiff::Timestamp, u32), HostError> {
        if owner.zone != TrustZone::Local
            || owner.strength != harw_types::AuthStrength::PeerCredential
            || owner.principal.kind() != PrincipalKind::Human
            || owner.principal.surface() != harw_types::IngressSurface::Tui
            || owner.agent.is_some()
            || owner.tenant.is_some()
            || owner.device.is_some()
            || !owner.caps.observe
        {
            return Err(HostError::Revoked);
        }
        self.try_with_current_durable_epoch(|current| {
            if current.get() != host_epoch {
                return Err(HostError::Revoked);
            }
            let record = self
                .load_for_owner_observation(session)?
                .ok_or(HostError::Revoked)?;
            if record.host_epoch != host_epoch
                || !record.fresh_human_origin
                || record.state.is_terminal()
                || record.workspace.is_some()
                || record.owner_agent.is_some()
            {
                return Err(HostError::Revoked);
            }
            if record
                .revalidate_creator_execution(owner, owner.principal.tier())?
                .maximum_tier
                < harw_types::PermissionTier::Operator
            {
                return Err(HostError::Revoked);
            }
            Ok((record.created_at, record.generation))
        })?
        .ok_or(HostError::Revoked)?
    }
}

/// Holds the authenticated transport policy current through a single callback.
pub type PlanStatusGate =
    Arc<dyn Fn(&mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> + Send + Sync>;

/// A composition that checks an independent grant on each call.
pub trait PlanStatusSource: Send + Sync {
    /// Only advertise to the selected, authenticated principal.
    fn admitted(&self, identity: &ClientIdentity, host_epoch: u64) -> bool;

    /// Include the opaque attachment in the binding and keep all authority
    /// and selected source revisions current until the callback returns.
    ///
    /// # Errors
    /// Reject inactive grants and stale, ambiguous or unavailable sources.
    fn with_status(
        &self,
        identity: &ClientIdentity,
        host_epoch: u64,
        record: &HostedSessionRecord,
        request: &PlanStatusRequest,
        attachment: &str,
        publish: &mut dyn FnMut(PlanStatusReply) -> Result<(), PortError>,
    ) -> Result<(), PortError>;
}

impl SessionHost {
    /// Install the independent projection service once before admitting clients.
    ///
    /// # Errors
    /// Returns an error if already installed.
    pub fn install_plan_status(&self, source: Arc<dyn PlanStatusSource>) -> Result<(), HostError> {
        self.inner
            .plan_status
            .set(source)
            .map_err(|_| HostError::Protocol("plan status already installed".into()))
    }
}

impl HostConnection {
    /// Bind one authenticated carrier. Required for remote connections.
    ///
    /// # Errors
    /// Returns an error on replacement.
    pub fn bind_plan_status_carrier(&self, gate: PlanStatusGate) -> Result<(), HostError> {
        self.plan_status_carrier
            .set(gate)
            .map_err(|_| HostError::Protocol("plan status carrier already bound".into()))
    }

    fn with_plan_carrier(
        &self,
        run: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if !self.ordinary_presence
            || self.client_domain.is_some()
            || self.identity.principal.kind() != PrincipalKind::Human
            || self.identity.agent.is_some()
            || self.host.is_draining()
            || !self.identity_is_current()
        {
            return Err(PortError::Revoked);
        }
        if let Some(carrier) = self.plan_status_carrier.get() {
            carrier(run)
        } else if self.identity.zone == TrustZone::Local && self.identity.device.is_none() {
            run()
        } else {
            Err(PortError::Revoked)
        }
    }

    pub(super) fn plan_status_available(&self) -> bool {
        let Some(source) = self.host.plan_status.get() else {
            return false;
        };
        if self.require_transport_admission().is_err() {
            return false;
        }
        let mut allowed = false;
        self.with_plan_carrier(&mut || {
            allowed = source.admitted(&self.identity, self.host.epoch);
            Ok(())
        })
        .is_ok()
            && allowed
    }

    // A replacement attachment on the same connection and at an unchanged
    // head must not inherit a prior inspect token. Exhaustion disables reads.
    pub(super) fn new_plan_attachment(&self) -> Option<u64> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if !self.plan_status.load(Ordering::Acquire) {
            return None;
        }
        NEXT.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()
    }

    fn check_plan_attachment(
        &self,
        state: &SlotState,
        request: &PlanStatusRequest,
    ) -> Result<u64, PortError> {
        let record = &state.record;
        if state.ephemeral
            || record.host_epoch != self.host.epoch
            || record.session_id != request.session_id
            || state.head_cursor() != request.head
            || !record.fresh_human_origin
            || record.state.is_terminal()
            || record.owner_agent.is_some()
            || record
                .revalidate_creator_execution(&self.identity, self.identity.principal.tier())
                .is_err()
        {
            return Err(PortError::Revoked);
        }
        state
            .attachments
            .iter()
            .find(|entry| {
                entry.connection == self.identity.connection
                    && entry.device == self.identity.device
                    && !entry.queue.is_closed()
            })
            .and_then(|entry| entry.plan_attachment)
            .ok_or(PortError::Revoked)
    }

    fn with_plan_status(
        &self,
        request: &PlanStatusRequest,
        publish: &mut dyn FnMut(PlanStatusReply) -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        request.validate()?;
        // granted() consults transport_admission. Never re-enter it from a
        // carrier holding the listener policy fence.
        if !self.plan_status.load(Ordering::Acquire) || !self.granted()?.observe {
            return Err(PortError::Revoked);
        }
        let source = self.host.plan_status.get().ok_or(PortError::Revoked)?;
        let mut delivered = false;
        self.with_plan_carrier(&mut || {
            // Contention cannot delay a transport policy change. Never wait
            // for a competing attachment or open a record on a client's behalf.
            let current_slot = || {
                self.host
                    .slots
                    .try_lock()
                    .ok()
                    .and_then(|slots| slots.get(&request.session_id).cloned())
                    .ok_or(PortError::Revoked)
            };
            let slot = current_slot()?;
            let (record, serial) = {
                let state = slot.state.try_lock().map_err(|_| PortError::Revoked)?;
                (
                    state.record.clone(),
                    self.check_plan_attachment(&state, request)?,
                )
            };
            let attachment = format!("{}-{serial}", self.identity.connection.0);
            source.with_status(
                &self.identity,
                self.host.epoch,
                &record,
                request,
                &attachment,
                &mut |candidate| {
                    if delivered {
                        return Err(PortError::Revoked);
                    }
                    let _decision = self
                        .host
                        .human_decision
                        .try_lock()
                        .map_err(|_| PortError::Revoked)?;
                    if self.host.is_draining() || !self.identity_is_current() {
                        return Err(PortError::Revoked);
                    }
                    self.host
                        .records
                        .try_with_current_durable_epoch(|current| {
                            if current.get() != self.host.epoch {
                                return Err(PortError::Revoked);
                            }
                            let state = slot.state.try_lock().map_err(|_| PortError::Revoked)?;
                            if !Arc::ptr_eq(&slot, &current_slot()?)
                                || self.check_plan_attachment(&state, request)? != serial
                                || state.record != record
                                || self
                                    .host
                                    .records
                                    .load_for_owner_observation(&request.session_id)
                                    .map_err(|_| PortError::Revoked)?
                                    .as_ref()
                                    != Some(&record)
                            {
                                return Err(PortError::Revoked);
                            }
                            candidate.validate_for(request)?;
                            publish(candidate)?;
                            delivered = true;
                            Ok(())
                        })
                        .map_err(|_| PortError::Revoked)?
                        .ok_or(PortError::Revoked)?
                },
            )
        })?;
        delivered.then_some(()).ok_or(PortError::Revoked)
    }

    pub(super) fn read_plan_status(
        &self,
        request: &PlanStatusRequest,
    ) -> Result<PlanStatusReply, PortError> {
        // A direct desktop port has no WebSocket dispatcher to consume its
        // one content-free bind. Rendering an existing result goes through
        // publish_plan_status and must never create a new receipt.
        if self.identity.zone != TrustZone::Local || self.identity.device.is_some() {
            return self.collect_plan_status(request);
        }
        let mut pending = self
            .local_plan_bind
            .try_lock()
            .map_err(|_| PortError::Revoked)?;
        let receipt = pending.take();
        if request.expected_binding.is_some() {
            let bind = PlanStatusRequest {
                expected_binding: None,
                ..request.clone()
            };
            if receipt
                .as_ref()
                .ok_or(PortError::Revoked)?
                .inspection(&bind)?
                != *request
            {
                return Err(PortError::Revoked);
            }
        }
        let reply = self.collect_plan_status(request)?;
        if request.expected_binding.is_none() {
            *pending = Some(Box::new(reply.clone()));
        } else if receipt.is_some_and(|bind| {
            reply.checked_at < bind.checked_at || jiff::Timestamp::now() >= bind.expires_at
        }) {
            return Err(PortError::Revoked);
        }
        Ok(reply)
    }

    fn collect_plan_status(
        &self,
        request: &PlanStatusRequest,
    ) -> Result<PlanStatusReply, PortError> {
        let mut reply = None;
        self.with_plan_status(request, &mut |candidate| {
            reply = Some(candidate);
            Ok(())
        })?;
        reply.ok_or(PortError::Revoked)
    }

    pub(super) fn publish_plan_status(
        &self,
        request: &PlanStatusRequest,
        reply: &PlanStatusReply,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        reply.validate_for(request)?;
        self.with_plan_status(request, &mut |candidate| {
            if candidate.binding != reply.binding
                || candidate.goal != reply.goal
                || candidate.plan != reply.plan
                || candidate.kanban != reply.kanban
                || candidate.expires_at < reply.expires_at
                || candidate.checked_at < reply.checked_at
            {
                return Err(PortError::Revoked);
            }
            reply.validate_for(request)?;
            transmit()
        })
    }
}
