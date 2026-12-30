//! A review belongs to one attached human and one live turn. Keeping the
//! issuer does not keep a connection, turn, slot or host alive.
use super::*;
use crate::{fanout::PushOutcome, membership::VerifiedUserMembership};
use harw_protocol::ApprovalKind;
use harw_session_store::approval::{HostedJobReview, PendingPatch};
use harw_types::{ApprovalActor, AuthStrength, IngressSurface, PermissionTier, Principal,
    PrincipalKind, RiskLevel, SystemClock, TrustZone};

#[derive(Clone)]
pub struct PatchIssuer {
    host: Weak<HostInner>,
    slot: Weak<Slot>,
    connection: Weak<AtomicBool>,
    admitted: Option<Weak<dyn Fn() -> bool + Send + Sync>>,
    closed: Option<watch::Receiver<bool>>,
    queue: AttachmentQueue,
    identity: ClientIdentity,
    member: Option<VerifiedUserMembership>,
    session: SessionId,
    generation: u32,
    turn: TurnId,
    tenant: TenantId,
    root: PathBuf,
    used: Arc<AtomicBool>,
    approved: Arc<std::sync::OnceLock<harw_types::ContentDigest>>,
}

pub(super) struct Waiting {
    issuer: PatchIssuer,
    wire: ApprovalRequest,
    continuation: PendingPatch,
}

impl Waiting {
    pub(super) fn id(&self) -> &ApprovalId { &self.wire.id }

    pub(super) fn ended(&self) -> bool {
        self.wire.is_expired(jiff::Timestamp::now()) || self.issuer.queue.is_closed()
            || self.issuer.connection.upgrade().is_none_or(|v| v.load(Ordering::Acquire))
            || self.issuer.closed.as_ref().is_some_and(|c| c.has_changed().is_err() || *c.borrow())
    }
}

fn human(id: &ClientIdentity) -> bool {
    if id.agent.is_some() || !id.caps.approve || !id.caps.observe || id.tenant.is_none()
        || id.principal.kind() != PrincipalKind::Human
        || !matches!(&id.actor, ApprovalActor::Operator { id: who } if who == id.principal.id())
    { return false; }
    match (id.zone, id.strength, id.principal.surface()) {
        (TrustZone::Local, AuthStrength::PeerCredential, IngressSurface::Tui) =>
            id.principal.tier() >= PermissionTier::Operator && id.device.is_none()
            && id.authenticated_node.is_none() && id.authenticated_key_fingerprint.is_none()
            && id.principal.id().strip_prefix("uid:").is_some_and(|s|
                s.parse::<u32>().is_ok_and(|uid| uid.to_string() == s)),
        (TrustZone::Remote, AuthStrength::MutualTls, IngressSurface::Gateway) =>
            id.principal.tier() == PermissionTier::Owner && id.authenticated_node.is_some()
            && id.authenticated_key_fingerprint.is_some_and(|k| k != [0; 32])
            && id.device.as_ref().is_some_and(|d| id.principal.id() == format!("device:{}", d.as_str())),
        _ => false,
    }
}

fn membership(host: &HostInner, id: &ClientIdentity) -> Result<Option<VerifiedUserMembership>, HostError> {
    if !human(id) { return Err(HostError::Revoked); }
    if !id.is_remote() { return Ok(None); }
    let resolver = host.user_memberships.get().ok_or(HostError::Revoked)?;
    let member = resolver.resolve_current(id)?.ok_or(HostError::Revoked)?;
    if !member.matches(id) || member.issued_revision == 0 || member.user_id.trim().is_empty()
        || !resolver.user_members(&member)?.iter().any(|(m, owner)| *owner && *m == member)
    { return Err(HostError::Revoked); }
    Ok(Some(member))
}

impl HostConnection {
    /// Capture an attached reviewer after hello. Session IDs alone grant no access.
    pub fn patch_issuer(&self, session: &SessionId) -> Result<PatchIssuer, HostError> {
        let granted = self.granted()?;
        if !self.ordinary_presence || !granted.observe || !granted.approve
            || self.identity.is_remote() && (self.transport_admission.is_none() || self.app_closed.is_none())
        { return Err(HostError::Revoked); }
        self.check_session_memory(session)?;
        let member = membership(&self.host, &self.identity)?;
        let slot = self.host.slot(session)?;
        let state = slot.state.try_lock().map_err(|_| HostError::Revoked)?;
        admit(&self.identity, granted, state.record.tenant.as_ref(), Need::Approve)?;
        let entry = state.attachments.iter().find(|e| e.connection == self.identity.connection
            && e.device == self.identity.device && !e.queue.is_closed()).ok_or(HostError::Revoked)?;
        let issuer = PatchIssuer {
            host: Arc::downgrade(&self.host), slot: Arc::downgrade(&slot),
            connection: Arc::downgrade(&self.app_visit),
            admitted: self.transport_admission.as_ref().map(Arc::downgrade),
            closed: self.app_closed.clone(), queue: entry.queue.clone(), identity: self.identity.clone(),
            member, session: session.clone(), generation: state.record.generation,
            turn: state.ring.active_turn().cloned().ok_or(HostError::Revoked)?,
            tenant: self.identity.tenant.clone().ok_or(HostError::Revoked)?,
            root: ledger(&self.host)?.root().to_path_buf(), used: Arc::new(AtomicBool::new(false)),
            approved: Arc::new(std::sync::OnceLock::new()),
        };
        self.host.with_approval_epoch(|| issuer.check(&self.host, &state))?;
        Ok(issuer)
    }

    /// The same currentness proof is required for the reviewed job registries.
    pub fn reviewed_job_issuer(&self, session: &SessionId) -> Result<PatchIssuer, HostError> {
        self.patch_issuer(session)
    }
}

fn ledger(host: &HostInner) -> Result<&harw_session_store::ApprovalStore, HostError> {
    Ok(host.approvals.durable().ok_or(HostError::Revoked)?.patch_store())
}

impl PatchIssuer {
    pub fn session(&self) -> &SessionId { &self.session }
    pub fn turn(&self) -> &TurnId { &self.turn }
    pub fn tenant(&self) -> &TenantId { &self.tenant }
    pub fn reviewer(&self) -> &Principal { &self.identity.principal }
    pub fn actor(&self) -> &ApprovalActor { &self.identity.actor }
    pub fn approvals_root(&self) -> &Path { &self.root }

    fn check(&self, host: &HostInner, state: &SlotState) -> Result<(), HostError> {
        let r = &state.record;
        if host.is_draining() || host.is_revoked(&self.identity) || self.queue.is_closed()
            || self.connection.upgrade().is_none_or(|v| v.load(Ordering::Acquire))
            || self.admitted.as_ref().is_some_and(|a| a.upgrade().is_none_or(|live| !live()))
            || self.closed.as_ref().is_some_and(|c| c.has_changed().is_err() || *c.borrow())
            || ledger(host)?.root() != self.root || state.ephemeral || r.host_epoch != host.epoch
            || r.session_id != self.session || r.generation != self.generation
            || r.tenant.as_ref() != Some(&self.tenant) || r.owner_agent.is_some()
            || !r.fresh_human_origin || r.owner_principal != self.reviewer().id()
            || !matches!(r.state, HostedState::Running | HostedState::WaitingForApproval
                | HostedState::WaitingForChild | HostedState::Queued { .. })
            || state.ring.is_finished() || state.ring.active_turn() != Some(&self.turn)
            || (host.share().is_some() && state.lease.is_none())
            || state.cancel.as_ref().map_or(!state.parked, |s| *s.borrow())
            || !state.attachments.iter().any(|e| e.connection == self.identity.connection
                && e.device == self.identity.device && e.queue.same_attachment(&self.queue)
                && !e.queue.is_closed())
            || r.revalidate_creator_execution(&self.identity, self.reviewer().tier())?.maximum_tier
                < PermissionTier::Operator
            || membership(host, &self.identity)? != self.member
        { return Err(HostError::Revoked); }
        Ok(())
    }

    /// Synchronous and fail-closed when the slot is busy. Does not enter the job store.
    pub fn current(&self) -> bool {
        let Some(host) = self.host.upgrade() else { return false };
        let Some(slot) = self.slot.upgrade() else { return false };
        let Ok(state) = slot.state.try_lock() else { return false };
        host.with_approval_epoch(|| self.check(&host, &state)).is_ok()
    }

    /// Only this connection's successful respond_sync branch can set the
    /// volatile proof. Rechecking the on-disk witness alone is insufficient.
    pub fn approved_patch(&self, review: &HostedJobReview<'_>) -> bool {
        let Some(expected) = self.approved.get() else { return false };
        let Some(host) = self.host.upgrade() else { return false };
        let Ok(store) = ledger(&host) else { return false };
        let Ok(wire) = serde_json::from_value::<ApprovalRequest>(review.payload.clone()) else { return false };
        self.current() && self.matches(&wire, review)
            && store.verify_hosted_job(review, &SystemClock).is_ok()
            && serde_json::to_vec(review.payload).is_ok_and(|v| harw_types::ContentDigest::of(&v) == *expected)
            && self.current()
    }

    /// Persist the exact replacement and enqueue it only on this connection.
    /// No waiting for a human under the caller's job or checkout locks.
    pub fn issue_patch(&self, wire: &ApprovalRequest, review: &HostedJobReview<'_>) -> Result<(), HostError> {
        let host = self.host.upgrade().ok_or(HostError::Revoked)?;
        let slot = self.slot.upgrade().ok_or(HostError::Revoked)?;
        let _decision = host.human_decision.try_lock().map_err(|_| HostError::Revoked)?;
        let mut state = slot.state.try_lock().map_err(|_| HostError::Revoked)?;
        self.check(&host, &state)?;
        if state.patch_review.as_ref().is_some_and(|p| p.issuer.turn != self.turn || p.ended()) {
            state.patch_review = None;
        }
        if state.patch_review.is_some()
            || state.driver_approval.as_ref().is_some_and(|w| w.id == wire.id)
            || host.driver.child_approval_waiting(&self.session, &wire.id)
            || host.tools.is_approval_waiting(&wire.id)?
            || host.approvals.session_of(&wire.id)?.is_some()
            || !self.matches(wire, review)
        { return Err(HostError::Revoked); }
        let envelope = FrameEnvelope { session_id: self.session.clone(),
            cursor: state.head_cursor(), frame: SessionFrame::ApprovalRequested(wire.clone()) };
        if serde_json::to_vec(&envelope).map_err(|_| HostError::Revoked)?.len() > 1024 * 1024 - 128
            || self.used.swap(true, Ordering::AcqRel) { return Err(HostError::Revoked); }
        let continuation = host.with_approval_epoch(|| {
            self.check(&host, &state)?;
            ledger(&host)?.issue_hosted_patch(review).map_err(|e| HostError::Storage(e.to_string()))
        })?;
        self.check(&host, &state)?;
        if self.queue.push(envelope) != PushOutcome::Queued { return Err(HostError::Revoked); }
        state.patch_review = Some(Waiting { issuer: self.clone(), wire: wire.clone(), continuation });
        Ok(())
    }

    fn matches(&self, wire: &ApprovalRequest, review: &HostedJobReview<'_>) -> bool {
        let ApprovalKind::DynamicTool { turn_id, tool_name, arguments: a } = &wire.kind else { return false };
        let Some(before) = a["before"].as_str() else { return false };
        let Some(after) = a["after"].as_str() else { return false };
        let Some(replacement) = a["replacement"].as_str() else { return false };
        let Some(path) = a["path"].as_str() else { return false };
        let Some(source) = a["source_epoch"].as_u64() else { return false };
        let now = jiff::Timestamp::now();
        turn_id == self.turn() && tool_name == "coding.publish-reviewed.v1"
            && wire.requested_at <= now && !wire.is_expired(now)
            && wire.timeout_at == ApprovalRequest::default_timeout_at(wire.requested_at)
            && wire.risk == RiskLevel::High
            && wire.decisions == [ReviewDecision::ApprovedOnce, ReviewDecision::Rejected]
            && wire.id.as_str() == review.request.as_str() && wire.id.as_str() != wire.work_id.as_str()
            && review.session == self.session() && review.scope.tenant() == self.tenant()
            && review.reviewer == self.actor() && review.reviewer_principal == self.reviewer()
            && serde_json::to_value(wire).ok().as_ref() == Some(review.payload)
            && a.as_object().is_some_and(|o| o.len() == 26)
            && a["job"] == wire.work_id.as_str()
            && a["staging"] == "temporary sibling, preserve attributes, replace once"
            && a["actor_role"] == "review_requester" && a["invocation_role"] == "staging_worker"
            && a["grant_revision"].as_u64().is_some_and(|n| n > 0) && source > 0
            && a["publication_epoch"].as_u64().is_some_and(|n| n > source.saturating_add(1))
            && ["invocation", "role", "worker_id", "session", "call", "job"].iter().all(|k|
                a[*k].as_str().is_some_and(|s| !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control)))
            && ["receipt","effect","before","after","worker","policy","scope_digest","source_launch","source_task"].iter()
                .all(|k| serde_json::from_value::<harw_types::ContentDigest>(a[*k].clone()).is_ok())
            && replacement.len() <= 65536 && !path.is_empty() && !path.chars().any(char::is_control)
            && path.split('/').all(|c| !c.is_empty() && !c.starts_with('.'))
            && before != after && harw_types::ContentDigest::of(replacement.as_bytes()).to_string() == after
            && a["receipt"].as_str().is_some_and(|receipt| wire.summary == format!(
                "Replace {path} once for {}. Before {before}. After {after}. Review {receipt}.", wire.work_id.as_str()))
    }
}

/// Called by respond_sync while holding the same human-decision and slot
/// guards as ordinary responses. A new connection cannot inherit a review.
pub(super) fn respond(connection: &HostConnection, state: &mut SlotState, params: &ApprovalRespondParams)
    -> Result<RespondResult, HostError>
{
    if state.patch_review.as_ref().is_some_and(Waiting::ended) {
        state.patch_review = None;
        return Ok(RespondResult::Expired);
    }
    let wait = state.patch_review.as_ref().ok_or(HostError::Revoked)?;
    let id = &connection.identity;
    if !wait.issuer.connection.ptr_eq(&Arc::downgrade(&connection.app_visit))
        || id.connection != wait.issuer.identity.connection || id.principal != *wait.issuer.reviewer()
        || id.actor != *wait.issuer.actor() || id.tenant.as_ref() != Some(wait.issuer.tenant())
        || wait.id() != &params.request_id
    { return Err(HostError::Revoked); }
    crate::approvals::validate_response(&wait.wire, params.decision, params.reason.as_deref())?;
    if wait.wire.is_expired(jiff::Timestamp::now()) { return Ok(RespondResult::Expired); }
    connection.host.with_approval_epoch(|| {
        wait.issuer.check(&connection.host, state)?;
        wait.continuation.resolve(ledger(&connection.host)?, &id.principal,
            wait.issuer.tenant(), params.decision, params.reason.clone(), &SystemClock)
            .map_err(|e| HostError::Storage(e.to_string()))?;
        Ok(())
    })?;
    if params.decision == ReviewDecision::ApprovedOnce {
        wait.issuer.check(&connection.host, state)?;
        let payload = serde_json::to_value(&wait.wire).map_err(|_| HostError::Revoked)?;
        let encoded = serde_json::to_vec(&payload).map_err(|_| HostError::Revoked)?;
        wait.issuer.approved.set(harw_types::ContentDigest::of(&encoded)).map_err(|_| HostError::Revoked)?;
    }
    wait.issuer.queue.push(FrameEnvelope { session_id: wait.issuer.session.clone(),
        cursor: state.head_cursor(), frame: SessionFrame::ApprovalResolved {
            request_id: params.request_id.clone(), decision: params.decision, by: id.actor_label(),
        } });
    state.patch_review = None;
    Ok(RespondResult::Resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::test_identity::{local, scoped, uia};

    #[test]
    fn patch_channel_rejects_uid_labels_agents_and_missing_transport_facts() {
        let tenant = TenantId::from_str("tenant");
        let mut id = scoped(7, PermissionTier::Operator, &tenant);
        assert!(human(&id));
        assert!(!human(&local(7, PermissionTier::Operator)));
        assert!(!human(&scoped(7, PermissionTier::Observer, &tenant)));
        let mut agent = uia(7, &["fs.read"]);
        agent.tenant = Some(tenant);
        assert!(!human(&agent));
        id.caps.approve = false;
        assert!(!human(&id));
        id.caps.approve = true;
        id.strength = AuthStrength::None;
        assert!(!human(&id));
        id.strength = AuthStrength::PeerCredential;
        id.actor = ApprovalActor::Operator { id: "local-tui".into() };
        assert!(!human(&id));
        id.actor = ApprovalActor::Operator { id: "uid:7".into() };
        id.principal = Principal::trusted_ingress(PrincipalKind::Model, "uid:7",
            IngressSurface::Tui, PermissionTier::Owner);
        assert!(!human(&id));
    }
}
