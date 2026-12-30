//! Deterministic nomination of one already linked command-evidence product
//! against an actual job-owned Goal/Plan target. No factory construction,
//! encoding, provider call, source-history read, or decision is performed.
use super::{CommandEvidenceCpu, LinkedAdvice, Purpose, StrandKind};
use harw_job_runtime::{JobState, StoredJob};
use harw_ops::work_driver::{observations::JobOwnedPolicyTarget, remaining_wall_at, start_budget_at};
use harw_session_store::{JobStore, job_store::{IssuedWorkerClaim, job_owned_policy::{
    ApprovedJobOwnedPolicy, JobOwnedPolicyRefusal as E, broker::JobOwnedPolicyTicket,
}}};
use harw_types::{ContentDigest, ItemId, job_owned_review::{JobOwnedReviewPolicy, JobOwnedReviewPurpose}};
use jiff::{SignedDuration, Timestamp};

/// Explicit host policy bounds, never decoded from an agent/tool/prompt.
/// Limits are chosen independently of the linked model's own ceiling.
#[derive(Clone, Copy)]
pub(crate) struct CommandPolicyLimits {
    pub max_calls:u16,
    pub max_millis_each:u32,
    pub max_total_millis:u32,
    pub max_observations:u16,
    pub max_source_bytes:u32,
    pub max_goal_advance:u64,
    pub max_age_millis:u32,
}
impl CommandPolicyLimits {
    fn valid(self)->bool {
        (1..=16).contains(&self.max_calls)
            && (1..=60_000).contains(&self.max_millis_each)
            && (self.max_millis_each..=u32::from(self.max_calls)*self.max_millis_each).contains(&self.max_total_millis)
            && self.max_observations<=128
            && (1..=16*1024*1024).contains(&self.max_source_bytes)
            && self.max_goal_advance<=128
            && (1..=3_600_000).contains(&self.max_age_millis)
    }

    fn bounded(self, compiled_each:u32, left_millis:u32)->Option<(u32,u32)> {
        if !self.valid() || compiled_each==0 || left_millis==0 {return None;}
        let each=self.max_millis_each.min(compiled_each).min(left_millis);
        let total=self.max_total_millis.min(u32::from(self.max_calls)*each).min(left_millis);
        (each>0 && total>=each).then_some((each,total))
    }
}

/// Exact immutable compiler-linked product, not an arbitrary supplied digest.
/// The release digest is the checked canonical AdviceIr digest, which binds
/// the exact pack digest; that pack pins ABI, implementation and weights.
/// Preserve the original borrowed product through the pending result.
pub(crate) struct SelectedCommandProduct<'a> {
    product:&'a LinkedAdvice<CommandEvidenceCpu>,
    owner:ContentDigest,
    release:ContentDigest,
    partition:ContentDigest,
}
impl<'a> SelectedCommandProduct<'a> {
    pub(crate) fn new(product:&'a LinkedAdvice<CommandEvidenceCpu>)->Option<Self> {
        if product.purpose()!=Purpose::CommandEvidenceEncoding
            || product.installed().kind!=StrandKind::CommandEvidenceEncoding
            || !product.command_budget()?.valid(){return None;}
        Some(Self {product,owner:product.owner().to_hex().parse().ok()?,
            release:product.release().to_hex().parse().ok()?,
            partition:product.partition().to_hex().parse().ok()?})
    }

    /// Build a descriptive policy only from current exact admitted row,
    /// deterministic target and reviewed compiler+host ceilings. A caller
    /// must repeat current target/physical owner checks before publication.
    pub(crate) fn policy(&self,jobs:&JobStore,issued:&IssuedWorkerClaim,row:&StoredJob,
        target:JobOwnedPolicyTarget,limits:CommandPolicyLimits,now:Timestamp)
        ->Option<JobOwnedReviewPolicy>{
        let claim=issued.claim_for(jobs)?;
        let lease=row.lease.as_ref()?;
        if row.job.id!=claim.job.id || row.scope!=claim.scope
            || row.job.kind!=claim.job.kind || row.job.attempts!=claim.job.attempts
            || row.job.state!=JobState::Running || !lease.matches_token(&claim.token)
            || row.lease_epoch!=claim.token.epoch || lease.expires_at<=now
            || start_budget_at(row,now).is_err() || !limits.valid(){return None;}
        let wall=remaining_wall_at(row,now);
        let wall_millis=u32::try_from(wall.as_millis()).unwrap_or(u32::MAX);
        let deadline=now.checked_add(SignedDuration::from_millis(i64::from(wall_millis.min(limits.max_age_millis)))).ok()?
            .min(lease.expires_at);
        if deadline<=now{return None;}
        let left=std::time::Duration::try_from(deadline.duration_since(now)).ok()?;
        let left_millis=u32::try_from(left.as_millis()).ok()?;
        let (max_millis_each,max_total_millis)=limits.bounded(self.product.command_budget()?.max_millis,left_millis)?;
        let policy=JobOwnedReviewPolicy {
            purpose:JobOwnedReviewPurpose::EncodeCommandEvidenceV1,
            work:row.job.id.clone(),scope_commitment:jobs.job_owned_review_scope(row).ok()?,
            target_commitment:target.commitment(),attempt:claim.job.attempts.checked_add(1)?,
            epoch:claim.token.epoch,from_goal_revision:target.goal_revision(),
            through_goal_revision:target.goal_revision().checked_add(limits.max_goal_advance)?,
            plan_revision:target.plan_revision(),asset:self.owner,release:self.release,partition:self.partition,
            max_calls:limits.max_calls,max_millis_each,max_total_millis,
            max_observations:limits.max_observations,max_source_bytes:limits.max_source_bytes,
            expires_at:deadline,
        };
        policy.valid().then_some(policy)
    }

    fn matches_policy(&self,policy:&JobOwnedReviewPolicy)->bool{
        policy.asset==self.owner && policy.release==self.release && policy.partition==self.partition
            && policy.purpose==JobOwnedReviewPurpose::EncodeCommandEvidenceV1
            && self.product.command_budget().is_some_and(|budget| policy.max_millis_each<=budget.max_millis)
    }
}

/// Pending ownership at the original worker. This borrows the exact linked
/// product, and can never be re-bound to a different package while waiting.
#[must_use]
pub(crate) struct CommandPolicyNomination<'a>{
    selected:SelectedCommandProduct<'a>,
    policy:JobOwnedReviewPolicy,
    review_digest:ContentDigest,
    ticket:JobOwnedPolicyTicket,
}
#[allow(dead_code)] // next typed native execution stage owns this handle
impl<'a> CommandPolicyNomination<'a>{
    pub(crate) fn new(selected:SelectedCommandProduct<'a>,policy:JobOwnedReviewPolicy,
        review_digest:ContentDigest,ticket:JobOwnedPolicyTicket)->Option<Self>{
        selected.matches_policy(&policy).then_some(Self{selected,policy,review_digest,ticket})
    }
    pub(crate) fn request(&self)->&ItemId{self.ticket.request()}
    /// Still no model call. Only this ticket can deliver the matching
    /// approved owner, paired with the unchanged product and declaration.
    pub(crate) fn try_take(&mut self)->Result<Option<ApprovedCommandPolicy<'a>>,E>{
        let Some(approval)=self.ticket.try_take()? else{return Ok(None);};
        if approval.review_digest()!=self.review_digest || !self.selected.matches_policy(&self.policy){
            return Err(E::ReviewMismatch);
        }
        Ok(Some(ApprovedCommandPolicy{product:self.selected.product,policy:self.policy.clone(),approval}))
    }
}

/// The result cannot be obtained without the actual correlated worker
/// ticket. Execution will still reserve against the original claim, read
/// the actual bounded sources and use the exact linked product.
#[allow(dead_code)]
pub(crate) struct ApprovedCommandPolicy<'a>{
    product:&'a LinkedAdvice<CommandEvidenceCpu>,
    policy:JobOwnedReviewPolicy,
    approval:ApprovedJobOwnedPolicy,
}

/// A distinct explicitly mounted local resource pool for this exact linked
/// command-evidence product, not the hosted turn pool. Installation checks
/// only the compiler contract and allocates permits, never constructs an
/// engine or grants source access. The pool must be shared by its owner.
#[allow(dead_code)]
pub(crate) struct CommandPolicyPool<'p>{
    product:&'p LinkedAdvice<CommandEvidenceCpu>,
    slots:tokio::sync::Semaphore,
}
#[derive(Debug)]
pub(crate) enum CommandPolicyError{
    Policy(E),
    Model(harw_native_model::Error),
}
impl std::fmt::Display for CommandPolicyError{
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{
        match self {Self::Policy(e)=>std::fmt::Display::fmt(e,f),Self::Model(e)=>std::fmt::Display::fmt(e,f)}
    }
}
impl std::error::Error for CommandPolicyError{}
impl From<E> for CommandPolicyError{
    fn from(error:E)->Self{Self::Policy(error)}
}
impl From<harw_native_model::Error> for CommandPolicyError{
    fn from(error:harw_native_model::Error)->Self{Self::Model(error)}
}

/// Typed advisory result only after cleanup and exact same-allocation
/// physical source readback. This is not Goal evidence or a domain effect.
#[allow(dead_code)]
pub(crate) struct CommandPolicyEncoding{
    output:harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceEmbeddings,
    readback:harw_ops::work_driver::observations::RecheckedStoreBoundCommandReview,
}
#[allow(dead_code)]
impl CommandPolicyEncoding{
    pub(crate) fn output(&self)->&harw_native_model_bridge::work_state::command_evidence_cpu::CommandEvidenceEmbeddings{&self.output}
    pub(crate) fn readback(&self)->&harw_ops::work_driver::observations::RecheckedStoreBoundCommandReview{&self.readback}
}
#[allow(dead_code)]
impl<'p> CommandPolicyPool<'p>{
    pub(crate) fn new(product:&'p LinkedAdvice<CommandEvidenceCpu>)->Option<Self>{
        SelectedCommandProduct::new(product)?;
        let budget=product.command_budget()?;
        Some(Self{product,slots:tokio::sync::Semaphore::new(usize::from(budget.slots))})
    }

    /// This is a blocking, typed host execution boundary, not a generic
    /// model or tool operation. The actual work owner supplies the exact
    /// sealed source visitor and the independent cancellation probe.
    /// No slot wait, no repeat spending, no raw source passed to the caller.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn encode<'s,'v:'s,F:FnMut()->bool>(
        &self,approved:&mut ApprovedCommandPolicy<'p>,jobs:&'s JobStore,max_millis:u32,
        external_abort:std::sync::Arc<dyn Fn()->bool+Send+Sync>,
        observe:impl FnOnce(&mut harw_session_store::job_store::job_owned_policy::BoundedJobOwnedPolicyReservation<'_>)
            ->Result<harw_ops::work_driver::observations::StoreBoundCommandReview<'s,'v,F>,E>,
    )->Result<CommandPolicyEncoding,CommandPolicyError>{
        use harw_native_model::{NativeModel,Error,Status};
        let selected=SelectedCommandProduct::new(self.product).ok_or(E::InvalidDeclaration)?;
        if !std::ptr::eq(self.product,approved.product) || !selected.matches_policy(&approved.policy)
            || max_millis==0 || max_millis>approved.policy.max_millis_each
            || max_millis>self.product.command_budget().ok_or(E::InvalidDeclaration)?.max_millis
            || external_abort(){return Err(E::Revoked.into());}
        // Busy is a refusal before spending the policy. Once a slot is
        // admitted the policy accounts the full requested wall, no refund.
        let _slot=self.slots.try_acquire().map_err(|_|Error::Busy)?;
        let mut reservation=approved.approval.reserve_bounded_with_live(jobs,max_millis,||!external_abort())?;
        let source=observe(&mut reservation)?;
        if !source.is_selected_by(&reservation){return Err(E::InvalidSource.into());}
        let review=source.review();
        if review.asset!=approved.policy.asset || review.release!=approved.policy.release
            || review.partition!=approved.policy.partition || review.purpose!=approved.policy.purpose
            || review.max_millis>max_millis || !approved.policy.permits_source(&review.source,Timestamp::now()){
            return Err(E::ReviewMismatch.into());
        }
        let input=source.coverage().coverage().input().clone();
        if input.rows().is_empty(){return Err(E::InvalidSource.into());}
        let count=input.rows().len();
        let scope=ContentDigest::of_domain_stream("harw.job-owned-command-encoding/v1",|writer|
            serde_json::to_writer(writer,review)).map_err(|_|E::InvalidDeclaration)?;
        let probe=reservation.abort_probe().ok_or(E::Revoked)?;
        let owner_abort=external_abort.clone();
        let abort:std::sync::Arc<dyn Fn()->bool+Send+Sync>=std::sync::Arc::new(move||probe()||owner_abort());
        if abort(){return Err(E::Revoked.into());}
        let pin=self.product.package_pin();
        let factory=self.product.factory();
        let model=NativeModel::<CommandEvidenceCpu>::default();
        let started=model.start(pin,factory.interface,self.product.weights(),scope,|package|{
            if abort(){return Err(Error::Cancelled);}
            let engine=(factory.construct)(package)?;
            if abort(){return Err(Error::Cancelled);}
            Ok(engine)
        });
        let result=started.and_then(|()|{
            if abort(){return Err(Error::Cancelled);}
            let stop=abort.clone();
            model.infer_pinned_cancellable(scope,pin,input,move||stop())
        });
        // Hold the real pool permit until the concrete engine is stopped
        // and dropped. No observation or positive result survives failure.
        let stopped=model.stop();
        let cleaned=model.status()==Status::Stopped;
        drop(model);
        stopped?;
        if !cleaned{return Err(Error::Unavailable.into());}
        let output=result?;
        if abort() || output.rows().len()!=count{return Err(E::Revoked.into());}
        let deadline=reservation.deadline();
        let readback=source.finish(&mut reservation)?;
        // The reservation's phase probe retires on successful finish too;
        // check the independent control and deadline, not that phase again.
        if external_abort() || std::time::Instant::now()>=deadline{return Err(E::Revoked.into());}
        Ok(CommandPolicyEncoding{output,readback})
    }
}

#[cfg(test)]
pub(super) mod tests{
    use super::*;
    /// Reuse the actual compiler fixture (no factory construction). The
    /// host nomination uses a real issued job, typed Goal/Plan projection
    /// and exact review ticket, without enabling the execution path.
    pub(in crate::native_advisory) fn verify_linked_policy_nomination(product:&LinkedAdvice<CommandEvidenceCpu>)
        ->Result<(),Box<dyn std::error::Error>>{
        use harw_job_runtime::{Budget,Job,JobKind,JobScope,RetryPolicy};
        use harw_ops::work_driver::observations::Source;
        use harw_plan::{Criterion,FilePlanStore,Goal,GoalId,GoalStatus,PlanAction,PlanId,PlanStore,VerificationStep};
        use harw_session_store::{ClaimRequest,job_store::job_owned_policy::{
            JobOwnedPolicyResponse,broker::JobOwnedPolicyBroker}};
        use harw_types::{ApprovalActor,IngressSurface,PermissionTier,Principal,PrincipalKind,
            ReviewDecision,TenantId,WorkId,WorkspaceId};
        use std::sync::Arc;
        let home=tempfile::tempdir()?;
        let tenant=TenantId::from_str("tenant");
        let workspace=WorkspaceId::from_str("workspace");
        let plan_id=PlanId::new("plan");
        let plans=FilePlanStore::new(&home.path().join("plans"))?;
        plans.create_for_tenant(plan_id.clone(),"synthetic".into(),Some(tenant.clone()),"fixture")?;
        plans.apply(PlanAction::BindGoal{goal_id:"goal".into()},"fixture")?;
        let plan=plans.current()?;
        let mut goal=Goal::draft(GoalId::new("goal"),"synthetic".into(),Some(tenant.clone()));
        goal.revision=3;goal.status=GoalStatus::Active;goal.plan_id=Some(plan_id);
        goal.plan_revision=Some(plan.revision);
        goal.acceptance_criteria.push(Criterion{description:"compile fixture".into(),
            verification:vec![VerificationStep::Command{cmd:"fixture".into(),expect_exit:0}]});
        let target=Source::capture(Some(&goal),Some(&plan)).and_then(|source|source.job_owned_policy_target()).ok_or("target")?;
        let jobs=Arc::new(JobStore::new(home.path()));
        let human=Principal::trusted_ingress(PrincipalKind::Human,"uid:42",IngressSurface::Tui,PermissionTier::Operator);
        let now=Timestamp::now();
        let mut job=Job::new(WorkId::new(),JobKind::Custom("work_driver".into()),Budget::unbounded(),
            RetryPolicy{max_attempts:1,base_delay:SignedDuration::from_secs(1),factor:1.0,
                max_delay:SignedDuration::from_secs(1),jitter:0.0},now);
        job.mark_ready(now)?;
        let ready=StoredJob{job,scope:JobScope::new(tenant.clone(),workspace.clone(),
            ApprovalActor::Operator{id:"uid:42".into()}),
            input:serde_json::json!({"goal_id":"goal","plan_id":"plan","requested_by":"uid:42","tenant":"tenant"}),
            submitted_at:now,not_before:now,lease:None,lease_epoch:0,completion:None,
            cancellation:None,revision:0,trace:None};
        jobs.admit(&ready)?;
        let issued=jobs.claim_worker_exact_issued(&ready,&ClaimRequest{
            worker_id:"fixture".into(),lease_ttl:SignedDuration::from_secs(60),now:Timestamp::now(),
        },||true)?;
        let row=jobs.get(&ready.job.id)?;
        // A pool allocates only permits from the exact compiler contract.
        let pool=CommandPolicyPool::new(product).ok_or("pool")?;
        assert!(std::ptr::eq(pool.product,product));
        assert_eq!(pool.slots.available_permits(),2);
        let first=pool.slots.try_acquire()?;
        let second=pool.slots.try_acquire()?;
        assert!(pool.slots.try_acquire().is_err());
        drop((first,second));
        assert_eq!(pool.slots.available_permits(),2);
        let selected=SelectedCommandProduct::new(product).ok_or("compiled product")?;
        let limits=CommandPolicyLimits{max_calls:3,max_millis_each:400,max_total_millis:900,
            max_observations:8,max_source_bytes:4096,max_goal_advance:2,max_age_millis:10000};
        let policy=selected.policy(&jobs,&issued,&row,target,limits,Timestamp::now()).ok_or("policy")?;
        assert_eq!(policy.asset.as_bytes(),product.owner().as_bytes());
        assert_eq!(policy.release.as_bytes(),product.release().as_bytes());
        assert_eq!(policy.partition.as_bytes(),product.partition().as_bytes());
        assert_eq!(policy.target_commitment,target.commitment());
        assert_eq!(policy.from_goal_revision,3);
        assert_eq!(policy.through_goal_revision,5);
        assert_eq!(policy.plan_revision,plan.revision.value());
        assert_eq!((policy.max_millis_each,policy.max_total_millis),(250,750));
        let foreign=Arc::new(JobStore::new(home.path()));
        assert!(selected.policy(&foreign,&issued,&row,target,limits,Timestamp::now()).is_none());
        let pending=jobs.prepare_job_owned_policy(&issued,policy.clone())?;
        let digest=pending.digest();
        let broker=JobOwnedPolicyBroker::new(&jobs,1).ok_or("broker")?;
        let ticket=broker.publish(pending)?;
        let mut nomination=CommandPolicyNomination::new(selected,policy.clone(),digest,ticket).ok_or("nomination")?;
        assert!(nomination.try_take()?.is_none());
        let decision=broker.prepare_response(JobOwnedPolicyResponse{
            request:nomination.request(),digest,decision:ReviewDecision::ApprovedOnce,
            principal:&human,tenant:&tenant,workspace:&workspace,
        })?;
        decision.commit(&human)?;
        let mut approved=nomination.try_take()?.ok_or("approved")?;
        assert!(std::ptr::eq(approved.product,product));
        assert_eq!(approved.policy,policy);
        assert_eq!(approved.approval.review_digest(),digest);
        let before=approved.approval.remaining();
        let first=pool.slots.try_acquire()?;
        let second=pool.slots.try_acquire()?;
        let busy=pool.encode::<fn()->bool>(&mut approved,&jobs,250,Arc::new(||false),
            |_|panic!("busy pool cannot read source or spend policy"));
        assert!(matches!(busy,Err(CommandPolicyError::Model(harw_native_model::Error::Busy))));
        assert_eq!(approved.approval.remaining(),before);
        drop((first,second));
        assert_eq!(jobs.get(&ready.job.id)?,row);
        Ok(())
    }

    #[test]
    fn host_limits_never_expand_compiled_or_lease_ceiling(){
        let l=CommandPolicyLimits{max_calls:3,max_millis_each:400,max_total_millis:900,
            max_observations:8,max_source_bytes:4096,max_goal_advance:2,max_age_millis:1000};
        assert_eq!(l.bounded(250,500),Some((250,500)));
        assert_eq!(l.bounded(1000,100),Some((100,100)));
        assert_eq!(l.bounded(250,0),None);
        assert_eq!(l.bounded(0,1000),None);
        assert_eq!(CommandPolicyLimits{max_calls:17,..l}.bounded(250,500),None);
        assert_eq!(CommandPolicyLimits{max_age_millis:0,..l}.bounded(250,500),None);
    }
}
