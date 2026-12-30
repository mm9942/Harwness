//! Live local human identity custody for a detached job-owned policy review.
//! This is not a review, grant, wire API, or claim. The worker's separate
//! mounted broker and exact scope must still admit every operation. In
//! particular, an unscoped local connection cannot declare its own tenant.
use super::*;
use harw_types::{ApprovalActor, AuthStrength, IngressSurface, PermissionTier, PrincipalKind, TrustZone};

/// No caller-supplied identity or tenant: this object can only be obtained
/// from an existing HostConnection after hello. It never keeps a host,
/// transport or caller alive and cannot be serialized or cloned.
pub struct LocalJobOperatorVisit {
    host: Weak<HostInner>,
    connection: Weak<AtomicBool>,
    admitted: Option<Weak<dyn Fn() -> bool + Send + Sync>>,
    closed: Option<watch::Receiver<bool>>,
    identity: ClientIdentity,
    retired: AtomicBool,
}

fn local_operator(id: &ClientIdentity) -> bool {
    id.zone == TrustZone::Local
        && id.strength == AuthStrength::PeerCredential
        && id.principal.kind() == PrincipalKind::Human
        && id.principal.surface() == IngressSurface::Tui
        && id.principal.tier() >= PermissionTier::Operator
        && id.caps.observe && id.caps.approve
        && id.agent.is_none() && id.device.is_none()
        && id.authenticated_node.is_none()
        && id.authenticated_key_fingerprint.is_none()
        && matches!(&id.actor, ApprovalActor::Operator { id: actor } if actor == id.principal.id())
        && id.principal.id().strip_prefix("uid:").is_some_and(|s|
            s.parse::<u32>().is_ok_and(|uid| uid.to_string() == s))
}

impl HostConnection {
    /// Capture the independent local human connection, without requiring an
    /// active session or turn. Only trusted application composition may use
    /// this visit; do not expose it through a generic tool or remote route.
    pub fn local_job_operator_visit(&self) -> Result<LocalJobOperatorVisit, HostError> {
        let granted = self.granted()?;
        if !self.ordinary_presence || self.client_domain.is_some()
            || !granted.observe || !granted.approve
            || !local_operator(&self.identity)
        {
            return Err(HostError::Revoked);
        }
        let visit = LocalJobOperatorVisit {
            host: Arc::downgrade(&self.host),
            connection: Arc::downgrade(&self.app_visit),
            admitted: self.transport_admission.as_ref().map(Arc::downgrade),
            closed: self.app_closed.clone(),
            identity: self.identity.clone(),
            retired: AtomicBool::new(false),
        };
        if visit.current_identity().is_none() {
            return Err(HostError::Revoked);
        }
        Ok(visit)
    }
}

impl LocalJobOperatorVisit {
    /// The trusted composition must bind this exact SessionHost allocation,
    /// not an unrelated listener which happens to authenticate the same uid.
    pub fn belongs_to(&self, host: &SessionHost) -> bool {
        self.host.ptr_eq(&Arc::downgrade(&host.inner)) && self.current_identity().is_some()
    }

    /// Current authenticated identity, not a permission to execute a job or
    /// a proof of the user's answer. A trusted broker adapter must derive
    /// its own exact mount scope, check for matching explicit tenant if any,
    /// and hold a current visit/epoch through its final decision fence.
    /// This read uses the host epoch store; call on the blocking host lane,
    /// not under a job mutation lock or on the UI/Tokio reactor.
    pub fn current_identity(&self) -> Option<&ClientIdentity> {
        if self.retired.load(Ordering::Acquire) {
            return None;
        }
        if !self.check_current() {
            self.retired.store(true, Ordering::Release);
            return None;
        }
        (!self.retired.load(Ordering::Acquire)).then_some(&self.identity)
    }

    /// Deliver only a move-only job-policy decision at the local host
    /// fence. The trusted mount supplies only a fast lifecycle predicate;
    /// all job/source reads must have completed before entering it.
    pub fn commit_job_policy_decision(
        &self, expected: &SessionHost,
        prepared: harw_session_store::job_store::job_owned_policy::broker::PreparedJobPolicyDecision,
        mount_live: impl FnOnce() -> bool,
    ) -> Result<(), harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal> {
        use harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal as E;
        self.with_local_decision_fence(expected, |principal| {
            if !mount_live() { return Err(E::Revoked); }
            prepared.commit(principal)
        }).map_err(|_| E::Revoked)?
    }

    /// Short trusted in-process decision fence. The callback must be a
    /// nonblocking in-memory delivery, never job-store I/O or model work.
    /// The host's human revocation/drain and durable epoch gates stay held
    /// through the final delivery. No wire input can supply this callback.
    pub(super) fn with_local_decision_fence<T>(
        &self, expected: &SessionHost, deliver: impl FnOnce(&harw_types::Principal) -> T,
    ) -> Result<T, HostError> {
        if !self.host.ptr_eq(&Arc::downgrade(&expected.inner))
            || self.retired.load(Ordering::Acquire) {
            return Err(HostError::Revoked);
        }
        let host = self.host.upgrade().ok_or(HostError::Revoked)?;
        let _decision = host.human_decision.try_lock().map_err(|_| HostError::Revoked)?;
        host.with_approval_epoch(|| {
            if self.retired.load(Ordering::Acquire) || !self.check_transport(&host) {
                self.retired.store(true, Ordering::Release);
                return Err(HostError::Revoked);
            }
            Ok(deliver(&self.identity.principal))
        })
    }

    fn check_current(&self) -> bool {
        let Some(host) = self.host.upgrade() else { return false; };
        host.with_approval_epoch(|| Ok(self.check_transport(&host))).unwrap_or(false)
    }

    fn check_transport(&self, host: &HostInner) -> bool {
        let Some(connection) = self.connection.upgrade() else { return false; };
        if connection.load(Ordering::Acquire) || host.is_draining()
            || host.is_revoked(&self.identity)
            || self.admitted.as_ref().is_some_and(|a| a.upgrade().is_none_or(|live| !live()))
            || self.closed.as_ref().is_some_and(|c| c.has_changed().is_err() || *c.borrow())
        {
            return false;
        }
        let current = host.connections.lock().ok().is_some_and(|connections|
            connections.get(&self.identity.connection).is_some_and(|entry|
                entry.identity.principal == self.identity.principal
                    && entry.identity.tenant == self.identity.tenant
                    && local_operator(&entry.identity)
                    && entry.granted.is_some_and(|caps| caps.observe && caps.approve)));
        if !current || connection.load(Ordering::Acquire) || host.is_draining()
            || host.is_revoked(&self.identity)
            || self.admitted.as_ref().is_some_and(|a| a.upgrade().is_none_or(|live| !live()))
            || self.closed.as_ref().is_some_and(|c| c.has_changed().is_err() || *c.borrow())
        {
            return false;
        }
        true
    }
}
