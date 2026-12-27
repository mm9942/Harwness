//! Only the gateway composition owns this registration. No serve poller,
//! transport handler, model tool or alternate approval surface.
use super::*;
use super::completion::{Completion, checkpoint::Checkpoint};
use harw_app_adapter_worker::execution::owner::{Assignment, Domain, Head, Ledger, OwnerConnection, Write, managed::{Custody, Managed, Native}};
use harw_operations::OpContext;
use harw_ops::workbench::app_effect::{Approved, Review, Scope};
use harw_types::{ItemId, ReviewDecision};

type Digest = [u8; 32];

/// Read by the enrolled native owner from its current authorization, never
/// inferred from membership, an application request or a successful login.
/// The decision is the exact immutable Pending digest shown to the owner.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::session_serve_remote) struct Authorization {
    pub domain: Domain,
    pub approval: Digest,
    pub decision: Digest,
    pub account: Digest,
    pub route: Digest,
    pub model: Digest,
}

/// These are the stable keys of the authenticated owner's balance book.
/// Include them in the permit *before* review so that recovery cannot move
/// a reservation to a different account, model, route or incarnation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::session_serve_remote) struct Allocation {
    pub account: Digest,
    pub route: Digest,
    pub model: Digest,
}

impl Allocation {
    fn commitment(self, domain: Domain, approval: Digest) -> Result<Digest, HostError> {
        if domain.owner == 0 || domain.generation == 0
            || [domain.incarnation, approval, self.account, self.route, self.model].contains(&[0; 32])
        {
            return Err(HostError::Revoked);
        }
        let bytes = serde_json::to_vec(&(domain, approval, self.account, self.route, self.model))
            .map_err(|_| HostError::Revoked)?;
        Ok(blake3::derive_key("harwness.paired.owner-allocation.v1", &bytes))
    }
}

pub(in crate::session_serve_remote) type Inspect = dyn Fn() -> Option<Authorization> + Send + Sync;

pub(super) struct Effect {
    expected: Authorization,
    inspect: Arc<Inspect>,
    proof: Option<Approved>,
    expires: Timestamp,
}

impl chat::OwnerEffect for Effect {
    fn current(&self, binding: Digest) -> bool {
        binding == self.expected.decision && Timestamp::now() < self.expires
            && (self.inspect)() == Some(self.expected)
    }

    fn consume_once(&mut self, binding: Digest) -> Result<(), HostError> {
        let proof = self.proof.take().ok_or(HostError::Revoked)?;
        if !proof.matches(binding) || !self.current(binding) {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

pub(in crate::session_serve_remote) struct Gateway {
    issuer: Issuer,
    worker: crate::job_worker::PairedWorker<Issuer>,
}

pub(in crate::session_serve_remote) struct Presentation {
    pending: issuance::Pending,
    review: Review,
    member: VerifiedUserMembership,
    domain: Domain,
    head: Head,
    allocation: Allocation,
    retained: Arc<Checkpoint>,
}

impl Presentation {
    // Only a trusted local presenter receives this scope. Never display
    // a digest as a substitute for the actual stage and requested rights.
    pub(in crate::session_serve_remote) fn scope(&self) -> (&ItemId, &Permit, Allocation, Digest, bool, bool) {
        let (permit, decision, first, original) = self.pending.review();
        (self.review.request(), permit, self.allocation, decision, first, original)
    }
}

/// A native receipt, never a request deserialized from a client. Only the
/// SDK owner sees the projection. Keep the private worker ticket in process.
pub(in crate::session_serve_remote) struct Installed {
    registration: IssuedRegistration,
    member: VerifiedUserMembership,
    stage: Digest,
    auth: Authorization,
    inspect: Arc<Inspect>,
    retained: Arc<Checkpoint>,
}

impl Installed {
    pub(in crate::session_serve_remote) fn registration(&self) -> &IssuedRegistration {
        &self.registration
    }
}

impl Custody for Checkpoint {
    fn head(&self, domain: Domain) -> Result<Head, ExecutionError> {
        self.current(domain)
    }

    fn advance_book(
        &self, ledger: &Ledger<'_>, db: &mut OwnerConnection, assignment: &Assignment<'_>,
        write: Write<'_>, current: impl FnMut() -> Result<u64, ExecutionError>,
    ) -> Result<Head, ExecutionError> {
        self.commit(ledger, db, assignment, write, current)
    }
}

impl Gateway {
    pub(in crate::session_serve_remote) fn register(issuer: Issuer) -> Result<Self, HostError> {
        let worker = crate::job_worker::PairedWorker::register(Issuer::claim_ready)?;
        Ok(Self { issuer, worker })
    }

    pub(in crate::session_serve_remote) fn present(
        &self, ctx: &OpContext, mut installation: ReviewedInstallation<'_>, allocation: Allocation,
        intent: issuance::Intent, retained: Arc<Checkpoint>, domain: Domain,
    ) -> Result<Presentation, HostError> {
        let member = installation.visit.member().clone();
        if domain.owner != installation.stage.job.owner {
            return Err(HostError::Revoked);
        }
        let head = retained.current(domain).map_err(|_| HostError::Revoked)?;
        installation.approval = allocation.commitment(domain, installation.approval)?;
        let pending = self.issuer.review_installation(&member, installation, intent)?;
        self.issuer.preflight(&pending)?;
        let (permit, binding, _, _) = pending.review();
        let index = &self.issuer.0;
        let profile = harw_home::profile_dir(&index.home, &index.profile)
            .map_err(|_| HostError::Revoked)?;
        let review = Review::begin(ctx, Scope {
            binding, tenant: permit.tenant.clone(), workspace: permit.workspace.clone(),
            session: permit.session.clone(), revision: permit.workbench_revision,
            expires: permit.expires,
        }, &harw_home::knowledge_dir(&profile)).ok_or(HostError::Revoked)?;
        Ok(Presentation { pending, review, member, domain, head, allocation, retained })
    }

    /// The independent owner holds the live enrollment through this call.
    /// inspect reads only its nonblocking, revocation-aware snapshot. No
    /// authority is inferred if this source has not been provisioned.
    pub(in crate::session_serve_remote) fn decide(
        &self, ctx: &OpContext, presented: Presentation, request: &ItemId,
        answer: ReviewDecision, inspect: Arc<Inspect>,
    ) -> Result<Installed, HostError> {
        let Presentation { pending, review, member, domain, head, allocation, retained } = presented;
        let (permit, binding, _, _) = pending.review();
        let stage = permit.reviewed_stage;
        let expires = permit.expires;
        let approval = permit.approval;
        // A rejection must still be recorded when the independent owner
        // goes away. No inspect or issuance callback runs on rejection.
        if answer != ReviewDecision::Rejected {
            self.issuer.preflight(&pending)?;
            if retained.current(domain).map_err(|_| HostError::Revoked)? != head {
                return Err(HostError::Revoked);
            }
        }
        let (registration, auth) = review.decide(ctx, request, binding, answer, |proof| {
            let _pin = retained.pin(domain, head).ok_or(HostError::Revoked)?;
            let auth = inspect().ok_or(HostError::Revoked)?;
            if auth.domain != domain || auth.decision != binding || auth.approval != approval
                || auth.account != allocation.account || auth.route != allocation.route || auth.model != allocation.model
            {
                return Err(HostError::Revoked);
            }
            let effect = Effect { expected: auth, proof: Some(proof), inspect: inspect.clone(), expires };
            let registration = self.issuer.issue(pending, Box::new(effect))?;
            Ok((registration, auth))
        }).ok_or(HostError::Revoked)??;
        Ok(Installed { registration, member, stage, auth, inspect, retained })
    }

    /// Invoke on the native worker thread for one selected durable Ready row.
    /// No ingress task polls or waits for a model. Borrowing this registration
    /// keeps the lane and issuer within the ingress lifetime.
    pub(in crate::session_serve_remote) fn run<N: Native>(
        &self, installed: &Installed, revision: u64, stage: &Stage<'_>,
        native: &mut N, caller: &N::Caller, grant: &N::Grant,
        recipient: &dyn harw_secrets::DekWrapper, ledger: &Ledger<'_>, db: &mut OwnerConnection,
    ) -> Result<Option<Completion>, HostError> {
        let r = &installed.registration;
        let expected = installed.auth;
        if stage.review_commitment().map_err(|_| HostError::Revoked)? != installed.stage
            || expected.domain.owner != stage.job.owner || ledger.domain != expected.domain
            || Timestamp::now() >= r.expires || (installed.inspect)() != Some(expected)
            || harw_app_adapter_worker::delivery::recipient(recipient)
                .map_err(|_| HostError::Revoked)? != r.recipient
        {
            return Err(HostError::Revoked);
        }
        installed.retained.current(expected.domain).map_err(|_| HostError::Revoked)?;
        let Some(admitted) = self.worker.claim(
            &self.issuer, &installed.member, &r.job, r.binding, revision,
        )? else { return Ok(None); };
        let assignment = Assignment {
            stage, claim: admitted.claim(), binding: r.binding,
            recipient: r.recipient, account: expected.account, route: expected.route, model: expected.model,
        };
        let mut owner = Managed::new(native, installed.retained.as_ref(), ledger, db, assignment);
        let outcome = self.issuer.run_managed(
            &installed.member, r.binding, &admitted, stage, &mut owner, caller, grant, recipient,
            &installed.retained, |owner, claim, _, _| {
                if claim != admitted.claim() { return Err(ExecutionError::Stale); }
                let row = owner.reopen()?;
                // The retained head is pinned inside run_managed at the
                // final store write. Check the same independent authorization
                // here, even if the job outlived the originating connection.
                let inspect = installed.inspect.clone();
                Ok((row, move |domain: Domain, _: Head| {
                    domain == expected.domain && inspect() == Some(expected)
                }))
            },
        );
        Ok(Some(outcome))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_cannot_switch_route_or_owner_incarnation() -> Result<(), HostError> {
        let owner = Domain { owner: 7, incarnation: [3; 32], generation: 1 };
        let allocation = Allocation { account: [4; 32], route: [5; 32], model: [6; 32] };
        let before = allocation.commitment(owner, [7; 32])?;
        for changed in [
            Allocation { account: [8; 32], ..allocation },
            Allocation { route: [8; 32], ..allocation },
            Allocation { model: [8; 32], ..allocation },
        ] {
            assert_ne!(before, changed.commitment(owner, [7; 32])?);
        }
        let replacement = Domain { incarnation: [9; 32], ..owner };
        assert_ne!(before, allocation.commitment(replacement, [7; 32])?);
        assert!(allocation.commitment(owner, [0; 32]).is_err());
        Ok(())
    }
}
