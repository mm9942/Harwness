//! Only the gateway composition owns this registration. No serve poller,
//! transport handler, model tool or alternate approval surface.
pub(in crate::session_serve_remote) mod series;
use super::completion::{Completion, checkpoint::Checkpoint};
use super::*;
use harw_app_adapter_worker::execution::owner::managed::{Admission, Cost, JobRef, Principal};
use harw_app_adapter_worker::execution::owner::{
    Assignment, Domain, Head, Ledger, OwnerConnection, Write,
    managed::{Custody, Managed, Native},
};
pub(in crate::session_serve_remote) use harw_app_adapter_worker::translation::tariff::Allocation;
use harw_app_adapter_worker::translation::{
    native::{Invocation, Owner, RouteNative},
    route::RouteStamps,
    tariff::ReviewedTariff,
};
use harw_core::ModelRequest;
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
    pub tariff: Digest,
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
        binding == self.expected.decision
            && Timestamp::now() < self.expires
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

/// A local owner-held source disclosure presentation, distinct from
/// translation-job presentation. No transport handler can construct this.
pub(in crate::session_serve_remote) struct BrowserPresentation {
    presentation: offer::OfferPresentation,
    recipient: Arc<harw_secrets::LocalHpkeDekWrapper>,
}
impl BrowserPresentation {
    pub(in crate::session_serve_remote) fn review(&self) -> (
        &ItemId, Digest, &harw_protocol::app_adapter::companion::Association,
        &SessionId, u32, harw_types::ContentDigest, Option<Digest>,
    ) { self.presentation.review() }
}

/// The private owner executor holds this ticket until source transfer has
/// completed; dropping it revokes the inbox. No ticket crosses the RPC plane.
pub(in crate::session_serve_remote) struct BrowserIntake(offer::OfferTicket);
impl BrowserIntake {
    pub(in crate::session_serve_remote) fn ready(&self) -> bool { self.0.ready() }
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
    pub(in crate::session_serve_remote) fn scope(
        &self,
    ) -> (&ItemId, &Permit, Allocation, Digest, bool, bool) {
        let (permit, decision, first, original) = self.pending.review();
        (
            self.review.request(),
            permit,
            self.allocation,
            decision,
            first,
            original,
        )
    }
}

/// A native receipt, never a request deserialized from a client. Only the
/// SDK owner sees the projection. Keep the private worker ticket in process.
pub(in crate::session_serve_remote) struct Installed {
    registration: IssuedRegistration,
    workspace: harw_types::WorkspaceId,
    revision: harw_types::ContentDigest,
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

fn wall_seconds() -> Option<u64> {
    u64::try_from(Timestamp::now().as_second()).ok()
}

/// Use only the already installed Workbench decision and its independent live
/// owner inspection. The provider cannot select account, model, or tariff.
/// The gateway's existing claim/member fences still run outside inference.
struct GatewayOwner<'a> {
    series: Option<series::Gate>,
    installed: &'a Installed,
    admission: &'a Admission,
    host: &'a SessionHost,
    input_bound: &'a dyn Fn(&ModelRequest) -> Option<u64>,
}
impl GatewayOwner<'_> {
    fn live(&self) -> bool {
        let i = self.installed;
        self.series.as_ref().is_none_or(series::Gate::live)
            && self.host.epoch() == i.registration.host_epoch
            && !self.host.is_draining()
            && Timestamp::now() < i.registration.expires
            && (i.inspect)() == Some(i.auth)
    }
}
impl Owner for GatewayOwner<'_> {
    type Caller = VerifiedUserMembership;
    type Grant = Authorization;
    fn now(&self) -> u64 {
        wall_seconds().unwrap_or(0)
    }
    fn bind(&mut self, caller: &Self::Caller) -> Result<(Principal, JobRef, Cost), ExecutionError> {
        if caller != &self.installed.member || !self.live() {
            return Err(ExecutionError::Revoked);
        }
        Ok((
            self.admission.principal.clone(),
            self.admission.request.job_ref,
            self.admission.ceiling,
        ))
    }
    fn authorize(
        &mut self,
        caller: &Self::Caller,
        grant: &Self::Grant,
        task: &Assignment<'_>,
    ) -> Result<Admission, ExecutionError> {
        if caller != &self.installed.member || grant != &self.installed.auth {
            return Err(ExecutionError::Denied);
        }
        self.current(task)?;
        Ok(self.admission.clone())
    }
    fn current(&self, task: &Assignment<'_>) -> Result<u64, ExecutionError> {
        let i = self.installed;
        let r = &i.registration;
        let a = i.auth;
        if !self.live()
            || task.stage.admission != self.admission
            || task.stage.job.owner != a.domain.owner
            || task.stage.review_commitment().ok() != Some(i.stage)
            || task.binding != r.binding
            || task.recipient != r.recipient
            || task.claim.job.id != r.job
            || task.claim.token.epoch != task.stage.claim_epoch
            || !task.claim.lease.matches_token(&task.claim.token)
            || Timestamp::now() >= task.claim.lease.expires_at
            || task.account != a.account
            || task.route != a.route
            || task.model != a.model
        {
            return Err(ExecutionError::Revoked);
        }
        wall_seconds().ok_or(ExecutionError::Revoked)
    }
    fn fence(
        &self,
        task: &Assignment<'_>,
    ) -> Result<Arc<dyn Fn() -> bool + Send + Sync>, ExecutionError> {
        self.current(task)?;
        let i = self.installed;
        let inspect = Arc::clone(&i.inspect);
        let series = self.series.clone();
        let expected = i.auth;
        let expires = i.registration.expires.min(task.claim.lease.expires_at);
        let deadline = task
            .stage
            .admission
            .request
            .deadline
            .min(task.stage.grant.expires_at)
            .min(task.stage.grant.plan.expires_at);
        let host = self.host.clone();
        let epoch = i.registration.host_epoch;
        Ok(Arc::new(move || {
            series.as_ref().is_none_or(series::Gate::live)
                && host.epoch() == epoch
                && !host.is_draining()
                && Timestamp::now() < expires
                && wall_seconds().is_some_and(|now| now < deadline)
                && inspect() == Some(expected)
        }))
    }
    fn tariff_commitment(&self, task: &Assignment<'_>) -> Result<Digest, ExecutionError> {
        self.current(task)?;
        Ok(self.installed.auth.tariff)
    }
    fn input_bound(&self, request: &ModelRequest) -> Option<u64> {
        (self.input_bound)(request)
    }
}

impl Custody for Checkpoint {
    fn head(&self, domain: Domain) -> Result<Head, ExecutionError> {
        self.current(domain)
    }

    fn advance_book(
        &self,
        ledger: &Ledger<'_>,
        db: &mut OwnerConnection,
        assignment: &Assignment<'_>,
        write: Write<'_>,
        current: impl FnMut() -> Result<u64, ExecutionError>,
    ) -> Result<Head, ExecutionError> {
        self.commit(ledger, db, assignment, write, current)
    }
}

impl Gateway {
    pub(in crate::session_serve_remote) fn register(issuer: Issuer) -> Result<Self, HostError> {
        let worker = crate::job_worker::PairedWorker::register(Issuer::claim_ready)?;
        Ok(Self { issuer, worker })
    }

    /// Begin the separate installation key proof and local human review. The
    /// protected installer supplies authenticated OS/custody inspection.
    pub(in crate::session_serve_remote) fn present_companion_enrollment(
        &self, ctx: &OpContext, visit: AppJobVisit, public: Vec<u8>, generation: u32,
        revision: harw_types::ContentDigest, inspect: Arc<companion::InstallationInspect>,
    ) -> Result<companion::EnrollmentPresentation, HostError> {
        self.issuer.present_companion_enrollment(ctx,visit,public,generation,revision,inspect)
    }

    pub(in crate::session_serve_remote) fn decide_companion_enrollment(
        &self, ctx: &OpContext, presented: companion::EnrollmentPresentation,
        request: &ItemId, answer: ReviewDecision, signature: &[u8],
    ) -> Result<Arc<companion::Enrollment>,HostError> {
        self.issuer.approve_companion_enrollment(ctx,presented,request,answer,signature)
    }

    /// First source-disclosure review on the existing authenticated owner
    /// visit. The local presenter must display the actual association, scope
    /// and recipient metadata; it may not synthesize approval from a job.
    pub(in crate::session_serve_remote) fn present_browser_source(
        &self, ctx: &OpContext, visit: AppJobVisit,
        owner: Arc<companion::Enrollment>, recipient: Arc<harw_secrets::LocalHpkeDekWrapper>,
        generation: u32, revision: harw_types::ContentDigest,
    ) -> Result<BrowserPresentation, HostError> {
        let wrapper: Arc<dyn harw_secrets::DekWrapper> = recipient.clone();
        let presentation = self.issuer.present_browser_offer(ctx, visit, owner, wrapper, generation, revision)?;
        Ok(BrowserPresentation { presentation, recipient })
    }

    /// Resolve exactly the local human review. Only the authenticated
    /// owner-channel delivery can publish the public recipient and one-time
    /// visit pin. It cannot deliver a private key or create job access.
    pub(in crate::session_serve_remote) fn decide_browser_source(
        &self, ctx: &OpContext, presented: BrowserPresentation,
        request: &ItemId, answer: ReviewDecision,
        inspect: Arc<offer::OfferInspect>,
        deliver: impl FnOnce(offer::OfferDelivery) -> Result<(), HostError>,
    ) -> Result<BrowserIntake, HostError> {
        let BrowserPresentation { presentation, recipient } = presented;
        let ticket = self.issuer.approve_browser_offer(ctx, presentation, request, answer, inspect)?;
        self.issuer.deliver_browser_offer(&ticket, recipient.as_ref(), deliver)?;
        Ok(BrowserIntake(ticket))
    }

    /// A separately reviewed translation job can use the returned candidate.
    /// Intake itself does not reserve budgets, issue a job or select a model.
    pub(in crate::session_serve_remote) fn take_browser_source(
        &self, intake: BrowserIntake,
    ) -> Result<harw_protocol::app_adapter::page::offer::BrowserSourceOffer, HostError> {
        self.issuer.take_browser_offer(intake.0)
    }

    pub(in crate::session_serve_remote) fn present(
        &self,
        ctx: &OpContext,
        mut installation: ReviewedInstallation<'_>,
        allocation: Allocation,
        intent: issuance::Intent,
        retained: Arc<Checkpoint>,
        domain: Domain,
        tariff: &ReviewedTariff,
    ) -> Result<Presentation, HostError> {
        let member = installation.visit.member().clone();
        if domain.owner != installation.stage.job.owner {
            return Err(HostError::Revoked);
        }
        let head = retained.current(domain).map_err(|_| HostError::Revoked)?;
        let a = installation.stage.admission;
        if allocation.tariff != tariff.commitment() {
            return Err(HostError::Revoked);
        }
        tariff
            .check(
                RouteStamps {
                    account: allocation.account,
                    route: allocation.route,
                    model: allocation.model,
                    resolution: a.request.budget_reservation.resolution,
                },
                wall_seconds().ok_or(HostError::Revoked)?,
                a.request.deadline,
                a.ceiling.tokens,
                a.ceiling.micros,
            )
            .map_err(|_| HostError::Revoked)?;
        installation.approval = allocation
            .commitment(domain, installation.approval)
            .map_err(|_| HostError::Revoked)?;
        let pending = self
            .issuer
            .review_installation(&member, installation, intent)?;
        self.issuer.preflight(&pending)?;
        let (permit, binding, _, _) = pending.review();
        let index = &self.issuer.0;
        let profile =
            harw_home::profile_dir(&index.home, &index.profile).map_err(|_| HostError::Revoked)?;
        let review = Review::begin(
            ctx,
            Scope {
                binding,
                tenant: permit.tenant.clone(),
                workspace: permit.workspace.clone(),
                session: permit.session.clone(),
                revision: permit.workbench_revision,
                expires: permit.expires,
            },
            &harw_home::knowledge_dir(&profile),
        )
        .ok_or(HostError::Revoked)?;
        Ok(Presentation {
            pending,
            review,
            member,
            domain,
            head,
            allocation,
            retained,
        })
    }

    /// The independent owner holds the live enrollment through this call.
    /// inspect reads only its nonblocking, revocation-aware snapshot. No
    /// authority is inferred if this source has not been provisioned.
    pub(in crate::session_serve_remote) fn decide(
        &self,
        ctx: &OpContext,
        presented: Presentation,
        request: &ItemId,
        answer: ReviewDecision,
        inspect: Arc<Inspect>,
    ) -> Result<Installed, HostError> {
        let Presentation {
            pending,
            review,
            member,
            domain,
            head,
            allocation,
            retained,
        } = presented;
        let (permit, binding, _, _) = pending.review();
        let stage = permit.reviewed_stage;
        let workspace = permit.workspace.clone();
        let revision = permit.workbench_revision;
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
        let (registration, auth) = review
            .decide(ctx, request, binding, answer, |proof| {
                let _pin = retained.pin(domain, head).ok_or(HostError::Revoked)?;
                let auth = inspect().ok_or(HostError::Revoked)?;
                if auth.domain != domain
                    || auth.decision != binding
                    || auth.approval != approval
                    || auth.account != allocation.account
                    || auth.route != allocation.route
                    || auth.model != allocation.model
                    || auth.tariff != allocation.tariff
                {
                    return Err(HostError::Revoked);
                }
                let effect = Effect {
                    expected: auth,
                    proof: Some(proof),
                    inspect: inspect.clone(),
                    expires,
                };
                let registration = self.issuer.issue(pending, Box::new(effect))?;
                Ok((registration, auth))
            })
            .ok_or(HostError::Revoked)??;
        Ok(Installed {
            registration,
            workspace,
            revision,
            member,
            stage,
            auth,
            inspect,
            retained,
        })
    }

    /// Concrete translation path for the locally enrolled owner, after one
    /// reviewed install and exact compiler snapshot. No client can create
    /// the Installed, retained tariff or tokenizer bound. The worker lane
    /// provides its own runtime; do not call from ingress or a transport task.
    pub(in crate::session_serve_remote) fn run_translation(
        &self,
        installed: &Installed,
        revision: u64,
        stage: &Stage<'_>,
        invocation: Invocation<'_>,
        input_bound: &dyn Fn(&ModelRequest) -> Option<u64>,
        recipient: &dyn harw_secrets::DekWrapper,
        ledger: &Ledger<'_>,
        db: &mut OwnerConnection,
    ) -> Result<Option<Completion>, HostError> {
        self.run_reviewed_translation(installed, revision, stage, invocation, input_bound,
            recipient, ledger, db, None)
    }

    /// The opt-in path consumes the one Workbench decision. No fallback to
    /// another route or implicit retry if consent disappears.
    pub(in crate::session_serve_remote) fn run_with_approved_series(
        &self,
        installed: &Installed,
        revision: u64,
        stage: &Stage<'_>,
        invocation: Invocation<'_>,
        input_bound: &dyn Fn(&ModelRequest) -> Option<u64>,
        recipient: &dyn harw_secrets::DekWrapper,
        ledger: &Ledger<'_>,
        db: &mut OwnerConnection,
        approved: series::approval::ApprovedRead<'_>,
        observe: &dyn Fn(&harw_protocol::app_adapter::series::Access,
            Option<&harw_app_adapter_worker::execution::owner::series::Hint>) -> bool,
    ) -> Result<Option<Completion>, HostError> {
        approved.run(observe, |review| {
            self.run_reviewed_translation(installed, revision, stage, invocation, input_bound,
                recipient, ledger, db, Some(review))
        })
    }

    fn run_reviewed_translation(
        &self,
        installed: &Installed,
        revision: u64,
        stage: &Stage<'_>,
        invocation: Invocation<'_>,
        input_bound: &dyn Fn(&ModelRequest) -> Option<u64>,
        recipient: &dyn harw_secrets::DekWrapper,
        ledger: &Ledger<'_>,
        db: &mut OwnerConnection,
        review: Option<series::Review<'_>>,
    ) -> Result<Option<Completion>, HostError> {
        let expected = installed.auth;
        if invocation.approved != installed.stage
            || invocation.tariff.commitment() != expected.tariff
            || invocation.route.stamps.account != expected.account
            || invocation.route.stamps.route != expected.route
            || invocation.route.stamps.model != expected.model
            || tokio::runtime::Handle::try_current().is_ok()
        {
            return Err(HostError::Revoked);
        }
        let live = invocation.live;
        let book = series::Bound::attach(installed, stage, review, live)?;
        let mut owner = GatewayOwner {
            series: book.gate(),
            installed,
            admission: stage.admission,
            host: &self.issuer.1,
            input_bound,
        };
        let mut native = RouteNative::new(&mut owner, invocation);
        self.run(
            &book,
            installed,
            revision,
            stage,
            &mut native,
            &installed.member,
            &expected,
            recipient,
            ledger,
            db,
        )
    }

    /// Invoke on the native worker thread for one selected durable Ready row.
    /// No ingress task polls or waits for a model. Borrowing this registration
    /// keeps the lane and issuer within the ingress lifetime.
    fn run<N: Native>(
        &self,
        book: &series::Bound<'_>,
        installed: &Installed,
        revision: u64,
        stage: &Stage<'_>,
        native: &mut N,
        caller: &N::Caller,
        grant: &N::Grant,
        recipient: &dyn harw_secrets::DekWrapper,
        ledger: &Ledger<'_>,
        db: &mut OwnerConnection,
    ) -> Result<Option<Completion>, HostError> {
        let r = &installed.registration;
        let expected = installed.auth;
        if stage.review_commitment().map_err(|_| HostError::Revoked)? != installed.stage
            || expected.domain.owner != stage.job.owner
            || ledger.domain != expected.domain
            || Timestamp::now() >= r.expires
            || (installed.inspect)() != Some(expected)
            || harw_app_adapter_worker::delivery::recipient(recipient)
                .map_err(|_| HostError::Revoked)?
                != r.recipient
        {
            return Err(HostError::Revoked);
        }
        installed
            .retained
            .current(expected.domain)
            .map_err(|_| HostError::Revoked)?;
        let Some(admitted) =
            self.worker
                .claim(&self.issuer, &installed.member, &r.job, r.binding, revision)?
        else {
            return Ok(None);
        };
        let assignment = Assignment {
            stage,
            claim: admitted.claim(),
            binding: r.binding,
            recipient: r.recipient,
            account: expected.account,
            route: expected.route,
            model: expected.model,
        };
        let mut owner = Managed::new(native, book, ledger, db, assignment);
        let outcome = self.issuer.run_managed(
            &installed.member,
            r.binding,
            &admitted,
            stage,
            &mut owner,
            caller,
            grant,
            recipient,
            &installed.retained,
            |owner, claim, commit, _| {
                if claim != admitted.claim() {
                    return Err(ExecutionError::Stale);
                }
                // The receipt is now authoritative. Run no new provider
                // operation on a missing approval, failed CAS or lost reply.
                book.settle(owner, stage, commit, || {
                    let request = Request::Result { job: r.job.clone() };
                    self.issuer.local_job(Origin::Dispatch(&installed.member), &request, |job| {
                        if job.binding != r.binding || job.reviewed_stage != installed.stage {
                            return Err(HostError::Revoked);
                        }
                        job.check_claim(&self.issuer.0.records, claim)
                    }).is_ok()
                })?;
                let row = owner.reopen()?;
                // The retained head is pinned inside run_managed at the
                // final store write. Check the same independent authorization
                // here, even if the job outlived the originating connection.
                let inspect = installed.inspect.clone();
                let series = book.gate();
                Ok((row, move |domain: Domain, _: Head| {
                    domain == expected.domain && inspect() == Some(expected)
                        && series.as_ref().is_none_or(series::Gate::live)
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
        let owner = Domain {
            owner: 7,
            incarnation: [3; 32],
            generation: 1,
        };
        let allocation = Allocation {
            account: [4; 32],
            route: [5; 32],
            model: [6; 32],
            tariff: [10; 32],
        };
        let before = allocation
            .commitment(owner, [7; 32])
            .map_err(|_| HostError::Revoked)?;
        for changed in [
            Allocation {
                account: [8; 32],
                ..allocation
            },
            Allocation {
                route: [8; 32],
                ..allocation
            },
            Allocation {
                model: [8; 32],
                ..allocation
            },
            Allocation {
                tariff: [8; 32],
                ..allocation
            },
        ] {
            assert_ne!(
                before,
                changed
                    .commitment(owner, [7; 32])
                    .map_err(|_| HostError::Revoked)?
            );
        }
        let replacement = Domain {
            incarnation: [9; 32],
            ..owner
        };
        assert_ne!(
            before,
            allocation
                .commitment(replacement, [7; 32])
                .map_err(|_| HostError::Revoked)?
        );
        assert!(allocation.commitment(owner, [0; 32]).is_err());
        Ok(())
    }
}
