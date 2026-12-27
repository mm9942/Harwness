//! Local installation decision for the trusted Workbench executor. No RPC,
//! enrollment fallback or authority constructor. Never use the transport
//! lifetime as the owner's revocation check.
use super::*;
use super::chat::OwnerEffect;
use std::sync::atomic::{AtomicBool, Ordering};

type Effect = dyn OwnerEffect + Send + Sync;
type Digest = [u8; 32];

struct Decision {
    binding: Digest,
    owner: Box<Effect>,
    retired: AtomicBool,
}

impl Decision {
    fn current(&self) -> bool {
        if self.retired.load(Ordering::Acquire) { return false; }
        if !self.owner.current(self.binding) {
            self.retired.store(true, Ordering::Release);
        }
        !self.retired.load(Ordering::Acquire)
    }
}

// A replacement can narrow access. It cannot replace the root authorization.
// The owner snapshots must remain nonblocking under the epoch and grant locks.
pub(super) struct LiveGrant {
    root: Arc<Decision>,
    recovery: Option<Decision>,
}

impl LiveGrant {
    pub(super) fn first(&self) -> bool { self.recovery.is_none() }

    pub(super) fn current(&self) -> bool {
        self.root.current() && self.recovery.as_ref().is_none_or(Decision::current)
    }
}

#[derive(Clone, Copy)]
pub(in crate::session_serve_remote) enum Intent { First, Restore }

// A local, non-Clone review tied to this exact visit. The caller hands its
// decision digest to the owner. Only the same object can complete the issue.
pub(super) struct Pending {
    permit: Permit,
    visit: AppJobVisit,
    companion: Option<Arc<companion::Enrollment>>,
    previous: Option<Arc<LiveGrant>>,
    original: bool,
    decision: Digest,
}

impl Pending {
    // The owner reviews the exact scope and the effective rights, never
    // just an opaque digest or an app-supplied claim of first issuance.
    pub(super) fn review(&self) -> (&Permit, Digest, bool, bool) {
        (&self.permit, self.decision, self.previous.is_none(), self.original)
    }
}

fn effect_binding(binding: Digest, first: bool, original: bool, review: Digest)
    -> Result<Digest, HostError>
{
    if binding == [0; 32] || review == [0; 32] || (first && !original) {
        return Err(HostError::Revoked);
    }
    let values = serde_json::to_vec(&(binding, first, original, review))
        .map_err(|_| HostError::Revoked)?;
    Ok(blake3::derive_key("harwness.app-adapter.installation-decision.v1", &values))
}

fn consume(
    mut owner: Box<Effect>, binding: Digest, previous: Option<&LiveGrant>,
) -> Result<Arc<LiveGrant>, HostError> {
    if !owner.current(binding) || previous.is_some_and(|p| !p.current()) {
        return Err(HostError::Revoked);
    }
    owner.consume_once(binding)?;
    let decision = Decision { binding, owner, retired: AtomicBool::new(false) };
    let live = Arc::new(match previous {
        Some(prior) => LiveGrant { root: prior.root.clone(), recovery: Some(decision) },
        None => LiveGrant { root: Arc::new(decision), recovery: None },
    });
    if !live.current() { return Err(HostError::Revoked); }
    Ok(live)
}

impl Issuer {
    // Resolve the original bytes for restoration before asking the owner.
    // Re-read everything under the exclusive grant lock when applying it.
    pub(super) fn review_installation(
        &self, member: &VerifiedUserMembership, reviewed: ReviewedInstallation<'_>,
        intent: Intent,
    ) -> Result<Pending, HostError> {
        let index = &self.0;
        let now = Timestamp::now();
        let association = match &reviewed.companion {
            Some(owner) => Some(owner.reviewed(index, member, &reviewed)?),
            None if reviewed.installation_key == member.key_fingerprint => None,
            None => return Err(HostError::Revoked),
        };
        if !reviewed.visit.belongs_to(&self.1) || reviewed.visit.member() != member
            || !reviewed.visit.current() || reviewed.installation_key == [0; 32]
            || reviewed.signer != reviewed.stage.admission.principal.signing_lineage
            || reviewed.resolve != (reviewed.single_literal_slot.is_some() || reviewed.stage.page.is_some())
            || reviewed.stage.page.is_some() && reviewed.single_literal_slot.is_some()
            || reviewed.recipient != harw_app_adapter_worker::delivery::recipient(
                reviewed.recipient_wrapper,
            ).map_err(|_| HostError::Revoked)?
            // Publication requires Result. Never start an unfinishable job.
            || !reviewed.result
            || reviewed.stage.admission.ceiling.tokens != reviewed.tokens
            || reviewed.expires <= now
            || now.duration_until(reviewed.expires) > SignedDuration::from_secs(900)
        {
            return Err(HostError::Revoked);
        }
        let mut permit = Permit {
            job: reviewed.job, profile: index.profile.clone(),
            gateway: index.gateway.clone(), gateway_key: index.gateway_key,
            tenant: member.tenant.clone(), user: member.user_id.clone(),
            device: member.device.clone(), node: member.node.clone(),
            installation_key: reviewed.installation_key, association,
            partition: reviewed.partition, signer: reviewed.signer,
            single_literal_slot: reviewed.single_literal_slot,
            page: reviewed.stage.page.map(|p| p.projection().clone()),
            membership_revision: member.issued_revision, session: reviewed.session,
            generation: reviewed.generation, host_epoch: index.epoch,
            workbench_revision: reviewed.workbench_revision,
            workspace: reviewed.workspace, approval: reviewed.approval,
            reviewed_stage: reviewed.stage.review_commitment().map_err(|_| HostError::Revoked)?,
            recipient: reviewed.recipient, issued: now, expires: reviewed.expires,
            tokens: reviewed.tokens, submit: true, status: true,
            result: reviewed.result, resolve: reviewed.resolve, pause: reviewed.pause,
            resume: reviewed.resume, cancel: reviewed.cancel,
        };
        let (previous, original) = match intent {
            Intent::First => (None, true),
            Intent::Restore => {
                let (_lock, bytes) = read_grant(&index.records, &permit.job)
                    .map_err(|_| HostError::Revoked)?;
                let request = Request::Submit { job: permit.job.clone() };
                let (old, job) = index.resolve(member, &request, &bytes)?;
                permit.issued = old.issued;
                if serde_json::to_vec(&permit).map_err(|_| HostError::Revoked)? != bytes {
                    return Err(HostError::Revoked);
                }
                let prior = index.visits.lock().map_err(|_| HostError::Revoked)?
                    .get(&job.binding).cloned().ok_or(HostError::Revoked)?;
                let same = prior.visit.same_connection(reviewed.visit);
                if (!same && prior.visit.current()) || !prior.authority.current() {
                    return Err(HostError::Revoked);
                }
                (Some(prior.authority), same && prior.original)
            }
        };
        let bytes = serde_json::to_vec(&permit).map_err(|_| HostError::Revoked)?;
        let request = Request::Submit { job: permit.job.clone() };
        let (_, job) = index.resolve(member, &request, &bytes)?;
        let mut review = [0; 32];
        getrandom::fill(&mut review).map_err(|_| HostError::Revoked)?;
        let decision = effect_binding(job.binding, previous.is_none(), original, review)?;
        Ok(Pending {
            permit, visit: reviewed.visit.clone(), companion: reviewed.companion,
            previous, original, decision,
        })
    }

    pub(super) fn preflight(&self, pending: &Pending) -> Result<(), HostError> {
        self.install_fence(pending, None).map(|_| ())
    }

    // The approval executor holds the live owner guard and allocation.
    // Consuming the decision is the only potentially blocking owner write.
    // Do it outside the host, membership, control and visits locks.
    pub(super) fn issue(
        &self, pending: Pending, owner: Box<super::gateway::Effect>,
    ) -> Result<IssuedRegistration, HostError> {
        self.install_fence(&pending, None)?;
        let live = consume(owner, pending.decision, pending.previous.as_deref())?;
        let binding = self.install_fence(&pending, Some(&live))?;
        let Pending { permit, original, previous, .. } = pending;
        let first_issue = previous.is_none();
        let association = permit.association;
        Ok(IssuedRegistration {
            binding, first_issue, association, job: permit.job, session: permit.session, generation: permit.generation,
            expires: permit.expires, partition: permit.partition, signer: permit.signer,
            installation_key: permit.installation_key, device: permit.device,
            tenant: permit.tenant, profile: permit.profile, gateway: permit.gateway,
            gateway_key: permit.gateway_key, membership_revision: permit.membership_revision,
            host_epoch: permit.host_epoch, recipient: permit.recipient,
            result: permit.result, resolve: permit.resolve, pause: original && permit.pause,
            resume: original && permit.resume, cancel: permit.cancel,
            single_literal_slot: permit.single_literal_slot, page: permit.page,
        })
    }

    fn install_fence(
        &self, pending: &Pending, publish: Option<&Arc<LiveGrant>>,
    ) -> Result<Digest, HostError> {
        let index = &self.0;
        let p = &pending.permit;
        let member = pending.visit.member();
        let request = Request::Submit { job: p.job.clone() };
        let name = format!("grant-{}", p.job.as_str());
        let bytes = serde_json::to_vec(p).map_err(|_| HostError::Revoked)?;
        if bytes.len() > 8192 || !pending.visit.belongs_to(&self.1) {
            return Err(HostError::Revoked);
        }
        let mut confirmed = None;
        let mut retired = Vec::new();
        mounted_epoch(&self.1, index.epoch, || {
            index.members.with_endpoint_members(std::slice::from_ref(member), &mut || {
                let records = index.records.records();
                let _lock = records.lock(&name).map_err(|_| PortError::Revoked)?;
                let read = || records.read_control(&name, 8192).map_err(|_| PortError::Revoked);
                let first = pending.previous.is_none();
                match (first, read()?) {
                    (true, None) => {}
                    (false, Some(old)) if old == bytes => {}
                    _ => return Err(PortError::Revoked),
                }
                let (_, job) = index.resolve(member, &request, &bytes)
                    .map_err(|_| PortError::Revoked)?;
                let prior = {
                    let visits = index.visits.lock().map_err(|_| PortError::Revoked)?;
                    let now = Timestamp::now();
                    if first && (visits.values().any(|a| a.job == p.job)
                        || visits.values().filter(|a| a.expires > now).count() >= 1024)
                    {
                        return Err(PortError::Revoked);
                    }
                    visits.get(&job.binding).cloned()
                };
                match (&pending.previous, prior) {
                    (None, None) if pending.original => {}
                    (Some(expected), Some(old)) if Arc::ptr_eq(expected, &old.authority) => {
                        let same = old.visit.same_connection(&pending.visit);
                        if (!same && old.visit.current()) || pending.original != (same && old.original)
                            || !expected.current()
                            || old.companion.is_some_and(|c| !c.current(c.association_id()))
                        {
                            return Err(PortError::Revoked);
                        }
                    }
                    _ => return Err(PortError::Revoked),
                }
                let check = || {
                    index.live(member, p).map_err(|_| PortError::Revoked)?;
                    let now = Timestamp::now();
                    if !pending.visit.current() || now < p.issued || now >= p.expires
                        || publish.is_some_and(|auth| !auth.current() || auth.first() != first)
                    {
                        return Err(PortError::Revoked);
                    }
                    if let Some(owner) = &pending.companion {
                        owner.current().map_err(|_| PortError::Revoked)?;
                    }
                    Ok(())
                };
                check()?;
                if let Some(authority) = publish {
                    if first {
                        records.write_control(&name, &bytes).map_err(|_| PortError::Revoked)?;
                    }
                    if read()?.as_deref() != Some(bytes.as_slice()) {
                        return Err(PortError::Revoked);
                    }
                    check()?;
                    let attachment = Attachment {
                        job: p.job.clone(), authority: authority.clone(),
                        companion: pending.companion.clone().map(companion::Session::new),
                        visit: pending.visit.clone(), expires: p.expires, original: pending.original,
                    };
                    let mut visits = index.visits.lock().map_err(|_| PortError::Revoked)?;
                    let now = Timestamp::now();
                    visits.retain(|_, row| {
                        if row.expires > now { return true; }
                        retired.push(row.clone());
                        false
                    });
                    if p.expires <= now || (first && visits.len() >= 1024) {
                        return Err(PortError::Revoked);
                    }
                    if let Some(old) = visits.insert(job.binding, attachment) {
                        retired.push(old);
                    }
                }
                confirmed = Some(job.binding);
                Ok(())
            }).map_err(|_| HostError::Revoked)
        })?;
        // Drop superseded owner handles only after leaving the lock chain.
        drop(retired);
        confirmed.ok_or(HostError::Revoked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only a fixture. A real decision lives in the independent owner journal.
    struct Review {
        expected: Digest,
        enabled: Arc<AtomicBool>,
        used: Arc<AtomicBool>,
        lose_ack: bool,
    }

    impl OwnerEffect for Review {
        fn current(&self, binding: Digest) -> bool {
            binding == self.expected && self.enabled.load(Ordering::Acquire)
        }

        fn consume_once(&mut self, binding: Digest) -> Result<(), HostError> {
            if !self.current(binding) || self.used.swap(true, Ordering::AcqRel) || self.lose_ack {
                return Err(HostError::Revoked);
            }
            Ok(())
        }
    }

    #[test]
    fn recovery_cannot_replace_or_expand_the_root_decision() -> Result<(), HostError> {
        let binding = [7; 32];
        let first = effect_binding(binding, true, true, [8; 32])?;
        let restore = effect_binding(binding, false, false, [8; 32])?;
        assert_ne!(first, restore);
        assert_ne!(restore, effect_binding(binding, false, true, [8; 32])?);
        assert_ne!(restore, effect_binding([9; 32], false, false, [8; 32])?);
        assert_ne!(restore, effect_binding(binding, false, false, [9; 32])?);
        assert!(effect_binding(binding, true, false, [8; 32]).is_err());
        let active = Arc::new(AtomicBool::new(true));
        let approve = |expected, enabled| Box::new(Review {
            expected, enabled, used: Arc::new(AtomicBool::new(false)), lose_ack: false,
        });
        let root = consume(approve(first, active.clone()), first, None)?;
        assert!(root.first() && root.current());
        let other = Arc::new(AtomicBool::new(true));
        let recovered = consume(approve(restore, other), restore, Some(&root))?;
        assert!(!recovered.first() && recovered.current());
        active.store(false, Ordering::Release);
        assert!(!recovered.current());
        active.store(true, Ordering::Release);
        assert!(!root.current() && !recovered.current());
        Ok(())
    }

    #[test]
    fn uncertain_decision_never_returns_a_live_attachment() {
        let used = Arc::new(AtomicBool::new(false));
        let approve = |lose_ack| Box::new(Review {
            expected: [4; 32], enabled: Arc::new(AtomicBool::new(true)),
            used: used.clone(), lose_ack,
        });
        assert!(consume(approve(false), [5; 32], None).is_err());
        assert!(!used.load(Ordering::Acquire));
        assert!(consume(approve(true), [4; 32], None).is_err());
        assert!(used.load(Ordering::Acquire));
        assert!(consume(approve(false), [4; 32], None).is_err());
    }
}
