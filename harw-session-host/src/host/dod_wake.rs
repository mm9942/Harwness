//! A private Owner visit for one enrolled device. The startup grant, live
//! Owner policy, accepted transport and exact membership remain independent.

use std::sync::Arc;

use harw_protocol::{
    ClientCaps, PortError,
    channel::ClientChannel,
    dod::{WakeReply, WakeRequest},
    session_wire::{HelloAck, HelloParams},
};
use harw_types::IngressSurface;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{ClientIdentity, HostConnection, HostInner, SessionHost};
use crate::{
    HostError,
    dod_read::{DodAuthority, DodDecisionGate, DodReadGrant, DodWakeProvider},
    membership::VerifiedUserMembership as Member,
};

pub(super) struct Service {
    grant: DodReadGrant,
    provider: DodWakeProvider,
    workers: Arc<Semaphore>,
}

impl Service {
    fn permit(&self) -> Result<OwnedSemaphorePermit, PortError> {
        Arc::clone(&self.workers)
            .try_acquire_owned()
            .map_err(|_| PortError::Busy("DoD wake busy".into()))
    }
}

impl SessionHost {
    /// Mount the independent wake grant after installing the exact read
    /// grant and live membership resolver. Neither read nor answer enables it.
    pub fn install_dod_wake(
        &self,
        grant: DodReadGrant,
        provider: DodWakeProvider,
    ) -> Result<(), HostError> {
        if self.inner.user_memberships.get().is_none()
            || !self
                .inner
                .dod_read
                .get()
                .is_some_and(|read| read.grant.same_scope(&grant))
        {
            return Err(HostError::Revoked);
        }
        self.inner
            .dod_wake
            .set(Service {
                grant,
                provider,
                workers: Arc::new(Semaphore::new(2)),
            })
            .map_err(|_| HostError::Denied("DoD wake already installed".into()))
    }

    /// Fence a disconnected local handoff against device or membership
    /// revocation, drain, epoch change and both startup grants. The caller
    /// must hold the live Owner and peer-pin policy across this method.
    /// Never wait for delivery, re-enter the host or do network I/O here.
    pub fn with_current_dod_wake_device(
        &self,
        member: &Member,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.inner.with_wake_device(member, None, effect)
    }
}

impl HostInner {
    fn with_wake_device(
        &self,
        member: &Member,
        connected: Option<&ClientIdentity>,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The listener may already hold a publication and registration.
        // Do not wait on another decision holding the reverse lock order.
        let _decision = self
            .human_decision
            .try_lock()
            .map_err(|_| PortError::Revoked)?;
        let revoked = match connected {
            Some(identity) => !member.matches(identity) || self.is_revoked(identity),
            None => self
                .revoked_devices
                .lock()
                .map_err(|_| PortError::Revoked)?
                .contains(&member.device),
        };
        if revoked
            || self.is_draining()
            || member.issued_revision == 0
            || member.user_id.trim().is_empty()
            || !self
                .dod_read
                .get()
                .is_some_and(|read| read.grant.matches_member(member))
            || !self
                .dod_wake
                .get()
                .is_some_and(|wake| wake.grant.matches_member(member))
        {
            return Err(PortError::Revoked);
        }
        // Connected and disconnected handoffs take the same locks after the
        // Owner policy. Keep the exact membership issuance through the effect.
        let registry = self.user_memberships.get().ok_or(PortError::Revoked)?;
        self.records
            .with_stable_epoch(self.epoch, || {
                registry.with_endpoint_members(std::slice::from_ref(member), effect)
            })
            .ok_or(PortError::Revoked)?
    }
}

pub(super) struct Visit {
    host: Arc<HostInner>,
    identity: ClientIdentity,
    member: Member,
    transport: DodAuthority,
    owner: DodAuthority,
    policy: DodDecisionGate,
    carrier: DodDecisionGate,
}

impl Visit {
    fn with_transport(
        &self,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The policy gate repeats the Owner, publication and listener checks
        // under their locks. Calling the snapshots inside it would re-enter
        // the listener registry. Each write poll acquires fresh guards.
        if !(self.transport)() || !(self.owner)() {
            return Err(PortError::Revoked);
        }
        (self.carrier)(&mut || (self.policy)(effect))
    }

    fn current(&self) -> bool {
        // The idle watch never grants an effect. It must not contend with a
        // legitimate in-flight commit for the host's decision mutex.
        !self.host.is_draining()
            && !self.host.is_revoked(&self.identity)
            && self.host.records.is_current_epoch(self.host.epoch)
            && self.with_transport(&mut || Ok(())).is_ok()
            && self
                .host
                .user_memberships
                .get()
                .is_some_and(|registry| registry.binding_is_current(&self.member).unwrap_or(false))
    }

    fn guard(&self, effect: &mut dyn FnMut() -> Result<(), PortError>) -> Result<(), PortError> {
        let mut applied = false;
        self.with_transport(&mut || {
            self.host
                .with_wake_device(&self.member, Some(&self.identity), &mut || {
                    if applied {
                        return Err(PortError::Revoked);
                    }
                    effect()?;
                    applied = true;
                    Ok(())
                })
        })?;
        applied.then_some(()).ok_or(PortError::Revoked)
    }

    fn execute(&self, request: WakeRequest) -> Result<WakeReply, PortError> {
        self.guard(&mut || Ok(()))?;
        let service = self.host.dod_wake.get().ok_or(PortError::Revoked)?;
        let mut attempted = false;
        let mut committed = false;
        let mut commit = |effect: &mut dyn FnMut() -> Result<(), PortError>| {
            if attempted {
                committed = false;
                return Err(PortError::Revoked);
            }
            attempted = true;
            self.guard(effect)?;
            committed = true;
            Ok(())
        };
        // The provider may have parsed a bearer. Never propagate application
        // diagnostics to the socket, including on conflicts or I/O errors.
        let reply =
            (service.provider)(&self.member, request.clone(), &mut commit).map_err(|error| {
                match error {
                    PortError::Busy(_) => PortError::Busy("DoD wake busy".into()),
                    PortError::Denied(_) => PortError::Denied("DoD wake denied".into()),
                    PortError::Protocol(_) => {
                        PortError::Protocol("invalid DoD wake request".into())
                    }
                    _ => PortError::Revoked,
                }
            })?;
        if !committed {
            return Err(PortError::Revoked);
        }
        reply.validate_for(&request)?;
        self.guard(&mut || Ok(()))?;
        Ok(reply)
    }
}

impl HostConnection {
    pub(super) async fn hello_wake(&self, params: HelloParams) -> Result<HelloAck, PortError> {
        if !ClientChannel::Dod.dod_wake_hello(
            params.wire_minor,
            params.requested_caps,
            &params.features,
        ) || !self.dod_projection_visit
            || self.local_dod.is_some()
            || self.client_domain.is_some()
            || !self.identity.caps.observe
            || self.identity.principal.surface() != IngressSurface::Gateway
            || !self.identity_is_current()
            || self.host.is_draining()
            || !self
                .host
                .dod_read
                .get()
                .is_some_and(|read| read.grant.admits(&self.identity))
        {
            return Err(PortError::Denied("DoD wake unavailable".into()));
        }
        let service = self
            .host
            .dod_wake
            .get()
            .filter(|wake| wake.grant.admits(&self.identity))
            .ok_or(PortError::Revoked)?;
        let permit = service.permit()?;
        let host = Arc::clone(&self.host);
        let identity = self.identity.clone();
        let transport = self.transport_admission.clone().ok_or(PortError::Revoked)?;
        let owner = self.dod_read_current.clone().ok_or(PortError::Revoked)?;
        let policy = self.dod_policy_gate.clone().ok_or(PortError::Revoked)?;
        let carrier = self
            .dod_carrier_gate
            .get()
            .cloned()
            .ok_or(PortError::Revoked)?;
        let visit = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let member = host
                .user_memberships
                .get()
                .ok_or(PortError::Revoked)?
                .resolve_current(&identity)
                .map_err(|_| PortError::Revoked)?
                .filter(|member| member.matches(&identity))
                .ok_or(PortError::Revoked)?;
            let visit = Arc::new(Visit {
                host,
                identity,
                member,
                transport,
                owner,
                policy,
                carrier,
            });
            visit.guard(&mut || Ok(()))?;
            Ok::<_, PortError>(visit)
        })
        .await
        .map_err(|_| PortError::Revoked)??;

        // Serialize with regular hello, leaving its grant empty. OBSERVE on
        // this socket describes only the negotiated registration protocol.
        let granted = self.granted.lock().map_err(|_| PortError::Revoked)?;
        if granted.is_some() || self.dod_wake.set(visit).is_err() {
            return Err(PortError::Protocol(
                "session.hello already completed".into(),
            ));
        }
        Ok(HelloAck {
            wire_minor: params.wire_minor,
            granted: ClientCaps::OBSERVE,
            features: params.features,
            host_epoch: self.host.epoch,
        })
    }

    /// Only a dedicated, authenticated wake visit needs a membership watch.
    #[doc(hidden)]
    pub fn dod_wake_armed(&self) -> bool {
        self.dod_wake.get().is_some()
    }

    #[doc(hidden)]
    pub fn dod_wake_current(&self) -> bool {
        self.dod_wake.get().is_none_or(|visit| visit.current())
    }

    pub(super) fn guard_wake(
        &self,
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.dod_wake.get().ok_or(PortError::Revoked)?.guard(write)
    }

    pub(super) async fn serve_wake(&self, request: WakeRequest) -> Result<WakeReply, PortError> {
        let visit = self
            .dod_wake
            .get()
            .cloned()
            .ok_or_else(|| PortError::Denied("DoD wake unavailable".into()))?;
        request.validate()?;
        let permit = self
            .host
            .dod_wake
            .get()
            .ok_or(PortError::Revoked)?
            .permit()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            visit.execute(request)
        })
        .await
        .map_err(|_| PortError::Busy("DoD wake unavailable".into()))?
    }
}
