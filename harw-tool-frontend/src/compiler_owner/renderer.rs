//! Atomic receipt for compiler data only. A successfully issued projection
//! is never a Capture, screenshot, browser effect or deployment approval.
use super::{check_blob, needs, BoundJob, ContentDigest, Diagnostic, Format, Frame, Frozen,
    Host, Node, Prepared, RenderInput, ToolCallId, ToolExecutionContext, MAX_ENVELOPE};
use crate::{evidence, handoff::{Binding, PeerEvidence, Route}};
use harw_job_core::{BudgetUsage, JobClaim, JobKind, JobOutcome, JobState, RunnerId, StoredJob};
use harw_job_runtime::coordinator::ExistingJobReview;
use harw_job_store::{ClaimTerms, Conflict};
use jiff::{SignedDuration, Timestamp};
use harw_job_store::{mechanics, FsJobRecordStore, StoreError};
use harw_knowledge::KnowledgeStore;
use harw_protocol::ApprovalRequest;
use harw_session_store::ApprovalStore;
use harw_types::{ApprovalActor, Clock};
use serde_json::{json, Value};

pub mod worker;

/// Only a server-assigned projection job may be completed by this module.
pub const KIND: &str = JobKind::FRONTEND_PROJECTION;
const INTENT: &str = "frontend-projection-v1";

/// Exact discriminator for the central owner's typed route table. This
/// predicate selects a handler only. It does not authorize any operation.
pub fn accepts_job_kind(kind: &JobKind) -> bool {
    kind.review_route() == harw_job_core::job::ReviewRoute::FrontendProjection
}

pub struct OwnerStamp {
    pub owner: ContentDigest,
    pub generation: u64,
    /// Full approved execution policy before binding the renderer instance.
    pub recipe: ContentDigest,
}

impl OwnerStamp {
    /// The owner includes this in Resolved.execution_policy before review.
    pub fn policy(&self, format: Format, frame: Frame) -> Result<ContentDigest, Diagnostic> {
        if self.generation == 0 || frame == Frame::Terminal {
            return Err(Diagnostic::Unavailable);
        }
        let bytes = serde_json::to_vec(&(KIND, self.owner, self.generation,
            self.recipe, label(format), frame)).map_err(|_| Diagnostic::Unavailable)?;
        Ok(ContentDigest::of(&bytes))
    }
}

fn label(format: Format) -> &'static str {
    match format { Format::Html => "html", Format::ReactData => "react-data" }
}

pub(super) fn verify_owner(host: &dyn Host, step: &Frozen, input: &RenderInput)
    -> Result<(), Diagnostic>
{
    let [Node::Render { frame, .. }] = step.draft().nodes() else {
        return Err(Diagnostic::UnsupportedFeature);
    };
    let [bundle] = step.binding().witnesses.as_slice() else {
        return Err(Diagnostic::Unavailable);
    };
    let (stamp, pin) = host.renderer_snapshot(step)?;
    pin.check(step, Some(*frame))?;
    if *frame != input.frame || pin.identity != input.identity
        || pin.complete.digest != input.digest || bundle.content != input.digest
        || stamp.policy(input.format, *frame)? != step.binding().execution_policy
    {
        return Err(Diagnostic::StaleRevision);
    }
    check_blob(&pin.complete, &input.envelope, MAX_ENVELOPE)?;
    host.renderer(step, input.format, *frame)
}

#[derive(Debug, PartialEq, Eq)]
pub enum Data { Html(String), ReactData(String) }

fn project(plan: &Prepared, input: &RenderInput) -> Result<Data, Diagnostic> {
    if plan.identity != input.identity || plan.digest != input.digest
        || input.format != plan.identity.target || input.frame == Frame::Terminal
        || ContentDigest::of(&input.envelope) != plan.digest
    {
        return Err(Diagnostic::StaleRevision);
    }
    let view = plan.plan.original();
    let bytes = match input.format {
        Format::Html => view.html(),
        Format::ReactData => view.react_data(),
    };
    if bytes.as_bytes() != input.payload() { return Err(Diagnostic::IncompatibleEvidence); }
    Ok(match input.format {
        Format::Html => Data::Html(bytes),
        Format::ReactData => Data::ReactData(bytes),
    })
}

/// Borrowed only during the existing owner's reviewed job boundary. The
/// owner holds its authority guard through commit. No store is opened here.
#[derive(Clone, Copy)]
pub struct Context<'a> {
    pub host: &'a dyn Host,
    pub jobs: &'a FsJobRecordStore,
    pub knowledge: &'a KnowledgeStore,
    pub approvals: &'a ApprovalStore,
    pub reviewer: &'a ApprovalActor,
    /// Rechecked even inside the pre-publication transaction. The profile
    /// host supplies its own authenticated visit in addition to this guard.
    pub reviewer_live: &'a (dyn Fn() -> bool + Sync),
    pub clock: &'a dyn Clock,
    pub ctx: &'a ToolExecutionContext,
    pub call: &'a ToolCallId,
    pub route: &'a Route,
    pub wire: &'a ApprovalRequest,
}

fn ready(row: &StoredJob, route: &Route, expected: &Value, now: Timestamp) -> bool {
    accepts_job_kind(&route.kind)
        && route.independent_reviewer()
        && row.job.kind == route.kind && row.job.id == route.work && row.scope == route.scope
        && row.job.budget == route.budget && &row.input == expected
        && row.job.state == JobState::Ready && row.job.retry.max_attempts == 1
        && row.job.attempts == 0 && row.job.usage == BudgetUsage::default()
        && row.lease_epoch == 0 && row.lease.is_none()
        && row.completion.is_none() && row.cancellation.is_none()
        && row.submitted_at <= now && row.not_before <= now && now < route.deadline
}

impl Context<'_> {
    fn authority(&self, step: &Frozen, input: &RenderInput) -> Result<(), Diagnostic> {
        let d = step.descriptor();
        if !(self.reviewer_live)() || self.ctx.workspace_only_reads()
            || self.ctx.cancel().is_none_or(|t| t.is_cancelled())
            || !self.host.available(d, needs(d.effect))
        {
            return Err(Diagnostic::Unavailable);
        }
        self.host.require(self.ctx, self.call, step.draft(), Some(step.binding()), needs(d.effect))?;
        evidence::check_session_revision(self.knowledge, self.ctx, step)?;
        verify_owner(self.host, step, input)
    }

    /// Validate the stored approval and complete Ready snapshot before an
    /// offer enters the registry. Never take a lease or contact the peer.
    pub fn check_registration(
        &self, job: &BoundJob, expected: &StoredJob, lease_ttl: SignedDuration,
    ) -> Result<(), Diagnostic> {
        let BoundJob::Render(step, input) = job else { return Err(Diagnostic::UnsupportedFeature) };
        self.authority(step, input)?;
        let binding = Binding::new(self.ctx, self.call, step, self.route)?;
        binding.check_review(self.approvals, self.wire, self.reviewer, self.clock)?;
        let now = self.clock.now();
        let end = now.checked_add(lease_ttl).map_err(|_| Diagnostic::Unavailable)?;
        if lease_ttl <= SignedDuration::ZERO || end > self.route.deadline
            || end > self.wire.timeout_at
            || lease_ttl > self.route.budget.max_wall.ok_or(Diagnostic::Unavailable)?
            || !ready(expected, self.route, &binding.job_input(self.wire)?, now)
        {
            return Err(Diagnostic::Unavailable);
        }
        Ok(())
    }

    /// Only the central owner can supply a scoped row and locked review.
    /// Its review must bind the authenticated principal, session, call,
    /// exact job scope, current rights, owner generation, approval and time.
    /// Never substitute an unconditional success or reopen the ledger.
    pub fn claim_projection(
        &self, job: &BoundJob, expected: StoredJob, runner: &RunnerId,
        lease_ttl: SignedDuration, review: ExistingJobReview,
    ) -> Result<JobClaim, Diagnostic> {
        self.check_registration(job, &expected, lease_ttl)?;
        let BoundJob::Render(step, input) = job else { return Err(Diagnostic::UnsupportedFeature) };
        let binding = Binding::new(self.ctx, self.call, step, self.route)?;
        let now = self.clock.now();
        let end = now.checked_add(lease_ttl).map_err(|_| Diagnostic::Unavailable)?;
        if end > self.route.deadline || end > self.wire.timeout_at {
            return Err(Diagnostic::Unavailable);
        }
        // All authority callbacks must avoid re-entering the job lock.
        // The existing store compares the complete row under lock and invokes
        // the owner's callback after syncing the staged claim, before rename.
        // A failed/uncertain publication must never trigger a second claim.
        self.jobs.claim_reviewed_projection(&expected, runner, ClaimTerms { now, lease_ttl },
            |row| {
                review(row)?;
                let current = self.clock.now();
                if current < now || current >= end || self.authority(step, input).is_err()
                    || binding.check_review(self.approvals, self.wire, self.reviewer, self.clock).is_err()
                    || self.clock.now() >= end || self.ctx.cancel().is_none_or(|t| t.is_cancelled())
                {
                    return Err(StoreError::Conflict {
                        id: row.job.id.as_str().to_owned(),
                        conflict: Conflict::Rejected { detail: "projection authority expired or revoked".to_owned() },
                    });
                }
                Ok(())
            },
        ).map_err(|_| Diagnostic::Reconcile)
    }
}

pub struct RendererOwner<'a> {
    context: Context<'a>,
    claim: &'a JobClaim,
    step: &'a Frozen,
    input: &'a RenderInput,
    binding: Binding<'a>,
    intent: Vec<u8>,
    receipt: Value,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    Unstarted,
    Cancelled,
    Committed(ContentDigest),
    /// Includes a durable intent with no confirmed terminal result.
    Reconcile,
}

pub enum Attempt<'s, 'a> {
    Staged(Staged<'s, 'a>),
    Existing(Recovery),
}

pub struct Staged<'s, 'a> {
    owner: &'s RendererOwner<'a>,
    data: Data,
    manifest: Vec<u8>,
}

enum Stop { Refused(Diagnostic), Uncertain }
impl From<StoreError> for Stop {
    fn from(_: StoreError) -> Self { Self::Uncertain }
}
impl From<Diagnostic> for Stop {
    fn from(d: Diagnostic) -> Self { Self::Refused(d) }
}
impl Stop {
    fn diagnostic(self) -> Diagnostic {
        match self { Self::Refused(d) => d, Self::Uncertain => Diagnostic::Reconcile }
    }
}

fn state(marker: Option<&[u8]>, expected: &[u8], state: JobState,
    completion: Option<&JobOutcome>, cancelled: bool, receipt: &Value) -> Recovery
{
    if marker.is_some_and(|m| m != expected) { return Recovery::Reconcile; }
    match (state, completion, cancelled, marker) {
        (JobState::Cancelled, Some(JobOutcome::Cancelled { .. }), true, _) => Recovery::Cancelled,
        (JobState::Running, None, false, None) => Recovery::Unstarted,
        (JobState::Completed, Some(JobOutcome::Succeeded { result }), false, Some(_))
            if result == receipt => Recovery::Committed(ContentDigest::of(expected)),
        _ => Recovery::Reconcile,
    }
}

impl<'a> RendererOwner<'a> {
    pub fn new(context: Context<'a>, job: &'a BoundJob, claim: &'a JobClaim)
        -> Result<Self, Diagnostic>
    {
        let BoundJob::Render(step, input) = job else { return Err(Diagnostic::UnsupportedFeature) };
        let c = &context;
        if !accepts_job_kind(&c.route.kind)
            || claim.job.id != c.route.work || claim.scope != c.route.scope
            || claim.job.kind != c.route.kind || claim.job.state != JobState::Running
            || claim.token.epoch != 1 || claim.job.retry.max_attempts != 1
        {
            return Err(Diagnostic::Unavailable);
        }
        let binding = Binding::new(c.ctx, c.call, step, c.route)?;
        let intent = serde_json::to_vec(&(KIND, &c.route.work, binding.job_input(c.wire)?,
            claim.token.endpoint_commitment(), step.effect_digest()?, input.digest,
            input.identity.source_revision, input.identity.generated_revision,
            label(input.format), input.frame, ContentDigest::of(input.payload())))
            .map_err(|_| Diagnostic::Unavailable)?;
        let receipt = json!({ "projection_v1": ContentDigest::of(&intent),
            "bundle": input.digest, "output": ContentDigest::of(input.payload()),
            "format": label(input.format) });
        Ok(Self { context, claim, step, input, binding, intent, receipt })
    }

    fn authority(&self) -> Result<(), Diagnostic> {
        self.context.authority(self.step, self.input)
    }

    fn live(&self, row: &StoredJob) -> Result<(), Diagnostic> {
        self.authority()?;
        let c = &self.context;
        self.binding.check_review(c.approvals, c.wire, c.reviewer, c.clock)?;
        self.binding.check_attempt(c.wire, row, self.claim, c.clock)
    }

    fn inspect_locked(&self, row: &StoredJob) -> Result<Recovery, Diagnostic> {
        let c = &self.context;
        if row.scope != c.route.scope || row.job.id != c.route.work
            || row.job.kind != c.route.kind || row.input != self.binding.job_input(c.wire)?
            || row.job.retry.max_attempts != 1 || row.job.attempts != 0
            || (row.job.state != JobState::Cancelled && row.lease_epoch != 1)
        {
            return Err(Diagnostic::Unavailable);
        }
        let marker = c.jobs.records().read_sidecar(INTENT, c.route.work.as_str())
            .map_err(|_| Diagnostic::Reconcile)?;
        Ok(state(marker.as_deref(), &self.intent, row.job.state,
            row.completion.as_ref().map(|x| &x.outcome), row.cancellation.is_some(), &self.receipt))
    }

    /// Read-only recovery. No producer invocation, retry or lease renewal.
    pub fn recover(&self) -> Result<Recovery, Diagnostic> {
        self.authority()?;
        let c = &self.context;
        let lock = c.jobs.records().lock_shared(c.route.work.as_str())
            .map_err(|_| Diagnostic::Reconcile)?;
        let row = c.jobs.load(&c.route.work).map_err(|_| Diagnostic::Reconcile)?;
        let result = self.inspect_locked(&row)?;
        if result == Recovery::Unstarted { self.live(&row)?; }
        lock.release().map_err(|_| Diagnostic::Reconcile)?;
        self.authority()?;
        Ok(result)
    }

    pub fn invoke<'s>(&'s self, plan: &Prepared) -> Result<Attempt<'s, 'a>, Diagnostic> {
        self.authority()?;
        if plan.identity != self.input.identity || plan.digest != self.input.digest {
            return Err(Diagnostic::StaleRevision);
        }
        let c = &self.context;
        let id = c.route.work.as_str();
        let records = c.jobs.records();
        let lock = records.lock(id).map_err(|_| Diagnostic::Reconcile)?;
        let row = c.jobs.load(&c.route.work).map_err(|_| Diagnostic::Reconcile)?;
        let prior = self.inspect_locked(&row)?;
        if prior != Recovery::Unstarted {
            lock.release().map_err(|_| Diagnostic::Reconcile)?;
            self.authority()?;
            return Ok(Attempt::Existing(prior));
        }
        self.live(&row)?;
        // This marker is a one-way reservation. It never proves completion.
        records.write_sidecar_checked::<Stop>(INTENT, id, &self.intent, || {
            self.live(&row)?;
            Ok(())
        }).map_err(Stop::diagnostic)?;
        lock.release().map_err(|_| Diagnostic::Reconcile)?;

        // The supervisor can revoke this lease while the pure producer runs.
        let current = || c.jobs.load(&c.route.work).map_err(|_| Diagnostic::Reconcile);
        self.live(&current()?)?;
        let data = project(plan, self.input)?;
        self.live(&current()?)?;
        let manifest = serde_json::to_vec(&self.receipt).map_err(|_| Diagnostic::Reconcile)?;
        Ok(Attempt::Staged(Staged { owner: self, data, manifest }))
    }
}

impl Staged<'_, '_> {
    /// Only the digest manifest crosses the trusted delivery boundary.
    pub fn manifest(&self) -> &[u8] { &self.manifest }

    /// The peer evidence must come from the existing authenticated channel.
    /// No output escapes before the job record is durable and re-read.
    pub fn commit(self, peer: &PeerEvidence<'_>) -> Result<(ContentDigest, Data), Diagnostic> {
        let owner = self.owner;
        let c = &owner.context;
        let checked = |row: &StoredJob| -> Result<(), Stop> {
            owner.live(row)?;
            let marker = c.jobs.records().read_sidecar(INTENT, c.route.work.as_str())?;
            if marker.as_deref() != Some(owner.intent.as_slice()) {
                return Err(Stop::Uncertain);
            }
            owner.binding.check_delivery(c.wire, row, owner.claim, c.clock, peer, &self.manifest)?;
            Ok(())
        };
        c.jobs.records().update_locked_checked::<_, Stop, _, _>(c.route.work.as_str(), |row| {
            checked(row)?;
            mechanics::complete_projection(row, &owner.claim.token, c.clock.now(),
                owner.receipt.clone())?;
            Ok(())
        }, || {
            // The lock still protects the pre-rename row, including its lease.
            checked(&c.jobs.load(&c.route.work)?)
        }).map_err(Stop::diagnostic)?;

        let Recovery::Committed(receipt) = owner.recover().map_err(|_| Diagnostic::Reconcile)?
            else { return Err(Diagnostic::Reconcile) };
        Ok((receipt, self.data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{open, BuildInput, Pin};
    use crate::Blob;
    use harw_frontend_ir::{Span, Syntax, Tag,
        bundle::required::{self, Contract, Identity, Obligation, Review}};

    pub(super) fn admission_fixture() -> (Route, StoredJob, Timestamp) {
        use harw_job_core::{Budget, Job, JobScope, RetryPolicy, WorkId};
        use harw_types::{TenantId, WorkspaceId};
        let now = Timestamp::UNIX_EPOCH;
        let route = Route {
            actor: harw_types::Principal::trusted_ingress(harw_types::PrincipalKind::Model,
                "worker", harw_types::IngressSurface::Child, harw_types::PermissionTier::Observer),
            reviewer_principal: harw_types::Principal::trusted_ingress(harw_types::PrincipalKind::Human,
                "fixture", harw_types::IngressSurface::Tui, harw_types::PermissionTier::Operator),
            agent_revision: ContentDigest::of(b"compiled"),
            work: WorkId::from_str("projection-fixture"),
            kind: JobKind::Custom(KIND.to_owned()),
            scope: JobScope::new(TenantId::from_str("tenant"), WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator { id: "fixture".to_owned() }),
            budget: Budget { max_tokens: Some(0), max_tool_calls: Some(0),
                max_wall: Some(SignedDuration::from_secs(15)) },
            deadline: Timestamp::MAX, channel_policy: ContentDigest::of(b"channel"),
        };
        let mut job = Job::new(route.work.clone(), route.kind.clone(), route.budget.clone(),
            RetryPolicy { max_attempts: 1, base_delay: SignedDuration::from_secs(1),
                max_delay: SignedDuration::from_secs(1), factor: 1.0, jitter: 0.0 }, now);
        job.state = JobState::Ready;
        let row = StoredJob {
            job, scope: route.scope.clone(), input: json!({"frontend_review_v1": "synthetic"}),
            submitted_at: now, not_before: now, lease: None, lease_epoch: 0,
            completion: None, cancellation: None, revision: 0, trace: None,
        };
        (route, row, now)
    }

    #[test]
    fn projection_rejects_same_surface_other_reviewer_and_self_review() {
        let (mut route, row, now) = admission_fixture();
        let same_surface = route.reviewer_principal.approval_actor();
        route.reviewer_principal = harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Human, "uid:7", harw_types::IngressSurface::Tui,
            harw_types::PermissionTier::Operator,
        );
        assert_eq!(same_surface, route.reviewer_principal.approval_actor());
        assert!(!ready(&row, &route, &row.input, now));
        route.reviewer_principal = harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Human, "fixture", harw_types::IngressSurface::Gateway,
            harw_types::PermissionTier::Owner,
        );
        assert!(ready(&row, &route, &row.input, now));
        route.actor = harw_types::Principal::trusted_ingress(
            harw_types::PrincipalKind::Model, "fixture", harw_types::IngressSurface::Child,
            harw_types::PermissionTier::Observer,
        );
        assert!(!ready(&row, &route, &row.input, now));
    }

    #[test]
    fn only_the_exact_projection_kind_can_be_claimed() {
        let (mut route, mut row, now) = admission_fixture();
        assert!(ready(&row, &route, &row.input, now));
        assert!(!accepts_job_kind(&JobKind::Worker));
        for name in ["process", "work_driver", "frontend.build", "frontend.compare", "frontend.projection.v10", ""] {
            route.kind = JobKind::Custom(name.to_owned());
            row.job.kind = route.kind.clone();
            assert!(!ready(&row, &route, &row.input, now));
        }
    }

    #[test]
    fn claim_rejects_wrong_scope_review_deadline_or_consumed_attempt() {
        let (route, row, now) = admission_fixture();
        assert!(!ready(&row, &route, &Value::Null, now));
        assert!(!ready(&row, &route, &row.input, route.deadline));
        for case in 0..8 {
            let mut other = row.clone();
            match case {
                0 => other.lease_epoch = 1,
                1 => other.job.attempts = 1,
                2 => other.job.retry.max_attempts = 2,
                3 => other.job.state = JobState::Cancelled,
                4 => other.job.usage.tokens = 1,
                5 => other.job.budget.max_tool_calls = Some(1),
                6 => other.not_before = Timestamp::MAX,
                _ => other.scope = harw_job_core::JobScope::new(
                    harw_types::TenantId::from_str("other"), row.scope.workspace().clone(),
                    row.scope.submitter().clone()),
            }
            assert!(!ready(&other, &route, &row.input, now));
        }
    }

    pub(super) fn fixture(target: Format) -> Result<(Prepared, RenderInput), Diagnostic> {
        let source = r#"export default (<p><Text id="title">A</Text></p>);"#;
        let identity = Identity {
            source_digest: *ContentDigest::of(source.as_bytes()).as_bytes(),
            profile: [1; 32], scope: [2; 32], policy: [3; 32],
            source_revision: 5, generated_revision: 9, syntax: Syntax::Jsx, target,
        };
        let checks = [Obligation {
            slot_key: "title", value_span: Span { start: 36, end: 37 },
            parent: Tag::Paragraph, case_ref: [5; 32],
        }];
        let contract = || Contract { identity, obligations: &checks };
        let expected_payload: &[u8] = match target {
            Format::Html => b"<p>A</p>",
            Format::ReactData => br#"[1,["o","p"],["t","A"],["c","p"]]"#,
        };
        let review = Review { contract: contract(), original: source, expected_payload };
        let reference = required::compile(source, Some(&contract()), &review)
            .map_err(|_| Diagnostic::IncompatibleEvidence)?;
        let digest = ContentDigest::of(reference.as_bytes());
        let build = BuildInput { pin: Pin {
            step: ContentDigest::of(b"fixture"), identity,
            complete: Blob { digest, bytes: reference.as_bytes().len() as u64 },
        }};
        let (artifact, plan) = build.prepare(source, Some(&contract()), &review)?;
        Ok((plan, open(&build.pin, digest, Frame::Phone, artifact.as_bytes())?))
    }

    #[test]
    fn producers_return_distinct_data_without_capture() -> Result<(), Diagnostic> {
        let (html, site) = fixture(Format::Html)?;
        let (react, app) = fixture(Format::ReactData)?;
        assert_eq!(project(&html, &site)?, Data::Html("<p>A</p>".into()));
        assert_eq!(project(&react, &app)?,
            Data::ReactData(r#"[1,["o","p"],["t","A"],["c","p"]]"#.into()));
        assert!(project(&html, &app).is_err());
        Ok(())
    }

    #[test]
    fn stale_plan_and_equal_length_replacement_are_refused() -> Result<(), Diagnostic> {
        let (mut plan, mut input) = fixture(Format::Html)?;
        plan.identity.generated_revision += 1;
        assert!(project(&plan, &input).is_err());
        plan.identity.generated_revision -= 1;
        input.envelope[input.offset + 3] = b'B';
        assert!(project(&plan, &input).is_err());
        // Even matching replacement metadata cannot turn plan A into output B.
        input.digest = ContentDigest::of(&input.envelope);
        plan.digest = input.digest;
        assert_eq!(project(&plan, &input), Err(Diagnostic::IncompatibleEvidence));
        Ok(())
    }

    #[test]
    fn renderer_generation_device_and_format_are_pinned() -> Result<(), Diagnostic> {
        let mut stamp = OwnerStamp { owner: ContentDigest::of(b"instance"),
            generation: 1, recipe: ContentDigest::of(b"recipe") };
        let original = stamp.policy(Format::Html, Frame::Desktop)?;
        assert_ne!(original, stamp.policy(Format::Html, Frame::Phone)?);
        assert_ne!(original, stamp.policy(Format::ReactData, Frame::Desktop)?);
        assert!(stamp.policy(Format::Html, Frame::Terminal).is_err());
        stamp.generation += 1;
        assert_ne!(original, stamp.policy(Format::Html, Frame::Desktop)?);
        stamp.generation = 0;
        assert!(stamp.policy(Format::Html, Frame::Desktop).is_err());
        Ok(())
    }

    #[test]
    fn durable_intent_never_restarts_and_cancel_wins_before_commit() {
        let result = json!({"projection_v1": "example"});
        let marker = b"intent";
        let running = |seen| state(seen, marker, JobState::Running, None, false, &result);
        assert_eq!(running(None), Recovery::Unstarted);
        assert_eq!(running(Some(marker)), Recovery::Reconcile);
        let cancelled = JobOutcome::Cancelled { reason: "synthetic".into() };
        assert_eq!(state(Some(marker), marker, JobState::Cancelled, Some(&cancelled), true, &result),
            Recovery::Cancelled);
        assert_eq!(state(Some(marker), marker, JobState::Cancelled, Some(&cancelled), false, &result),
            Recovery::Reconcile);
    }

    #[test]
    fn replay_needs_matching_terminal_outcome_and_exact_marker() {
        let result = json!({"projection_v1": "example"});
        let success = JobOutcome::Succeeded { result: result.clone() };
        let read = |marker: Option<&[u8]>, receipt: &Value| {
            state(marker, b"intent", JobState::Completed, Some(&success), false, receipt)
        };
        let expected = Recovery::Committed(ContentDigest::of(b"intent"));
        assert_eq!(read(Some(b"intent"), &result), expected);
        assert_eq!(read(Some(b"intent"), &result), expected);
        assert_eq!(read(None, &result), Recovery::Reconcile);
        assert_eq!(read(Some(b"foreign"), &result), Recovery::Reconcile);
        assert_eq!(read(Some(b"intent"), &Value::Null), Recovery::Reconcile);
    }
}
