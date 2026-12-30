//! Local job review custody. These objects never persist or cross a process.
//! The policy describes a reviewed resource ceiling, not model authority.
//! The actual host must present the exact pending notice on an authenticated
//! ingress, reserve a verified linked product and enforce source-read limits.
use super::*;
use harw_types::job_owned_review::{JobOwnedReview, JobOwnedReviewPolicy, JobOwnedReviewSource, JobOwnedCognitionRequest};
use harw_types::{ItemId, ReviewDecision};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Weak;
use std::time::{Duration, Instant};

pub mod broker;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobOwnedPolicyRefusal {
    InvalidDeclaration,
    ForeignOwner,
    ClaimChanged,
    AlreadyPrepared,
    ReviewMismatch,
    Denied,
    Expired,
    Exhausted,
    Revoked,
    InvalidSource,
    AlreadySelected,
}
impl std::fmt::Display for JobOwnedPolicyRefusal {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        write!(f, "job-owned policy refused: {:?}", self)
    }
}
impl std::error::Error for JobOwnedPolicyRefusal {}

use JobOwnedPolicyRefusal as E;
type R<T> = Result<T, E>;

fn authenticated_local_tui(principal:&Principal)->bool{
    principal.kind()==PrincipalKind::Human && principal.surface()==IngressSurface::Tui
        && principal.tier()>=PermissionTier::Operator && !principal.id().trim().is_empty()
}

#[derive(Clone)]
struct Binding {
    store: Weak<JobStore>,
    source:Weak<RecordStore<StoredJob>>,
    owner_live: Weak<AtomicBool>,
    original: JobClaim,
    policy: JobOwnedReviewPolicy,
}

impl Binding {
    fn allows_human(&self,principal:&Principal,tenant:&TenantId,workspace:&WorkspaceId)->bool{
        authenticated_local_tui(principal)
            && self.original.scope.tenant()==tenant && self.original.scope.workspace()==workspace
            && matches!(self.original.scope.submitter(),ApprovalActor::Operator{id}
                if id==principal.id())
    }

    fn check(&self, jobs: &JobStore) -> R<StoredJob> {
        if self.store.upgrade().is_none_or(|owner| !std::ptr::eq(owner.as_ref(),jobs)) {
            return Err(E::ForeignOwner);
        }
        let live = self.owner_live.upgrade().filter(|v|v.load(Ordering::Acquire)).ok_or(E::Revoked)?;
        if Timestamp::now() >= self.policy.expires_at { return Err(E::Expired); }
        let store=self.source.upgrade().ok_or(E::Revoked)?;
        if !source_root_current(jobs.root(),&store){
            live.store(false,Ordering::Release);
            return Err(E::Revoked);
        }
        let (row,held)=match jobs.lock_live_claim_read_in(&store,&self.original.token) {
            Ok(value)=>value,
            Err(_)=>{
                if !source_root_current(jobs.root(),&store){
                    live.store(false,Ordering::Release);
                    return Err(E::Revoked);
                }
                return Err(E::ClaimChanged);
            }
        };
        let direct = matches!(driver_launch_origin(&row,&store).ok(),Some(DriverLaunch::Direct));
        if !direct{return Err(E::ClaimChanged);}
        self.validate_row(jobs,&row)?;
        if held.still_live().is_err(){
            if held.root_retired.load(Ordering::Acquire) {
                live.store(false,Ordering::Release);
                return Err(E::Revoked);
            }
            return Err(E::ClaimChanged);
        }
        if !live.load(Ordering::Acquire) { return Err(E::Revoked); }
        Ok(row)
    }

    fn validate_row(&self,jobs:&JobStore,row:&StoredJob)->R<()> {
        if !matches!(&row.job.kind,harw_job_core::JobKind::Custom(kind) if kind=="work_driver")
            || row.input.get("personal_execution").is_some()
            || row.input.get("work_kind").is_some()
            || row.input.get("project_observation_origin").is_some()
            || row.input.get("admitted_launch_digest").is_some()
            || row.input.get("prerequisites").is_some_and(|v| !v.is_null())
            || row.input.get("goal_id").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
            || row.input.get("plan_id").and_then(serde_json::Value::as_str).is_none_or(str::is_empty)
            || row.input.get("tenant").and_then(serde_json::Value::as_str) != Some(row.scope.tenant().as_str())
            || !matches!(row.scope.submitter(),ApprovalActor::Operator{id}
                if row.input.get("requested_by").and_then(serde_json::Value::as_str)==Some(id.as_str()))
            || row.job.id != self.policy.work || row.scope != self.original.scope
            || row.job.attempts.checked_add(1) != Some(self.policy.attempt)
            || row.lease_epoch != self.policy.epoch
            || jobs.job_owned_review_scope(row).ok() != Some(self.policy.scope_commitment)
            || row.job.budget.check(&row.job.usage).is_err()
            || !row.admits_endpoint_attempt(self.policy.attempt,self.policy.epoch,
                self.original.token.endpoint_commitment(),Timestamp::now())
            || row.lease.as_ref().is_none_or(|lease|!lease.matches_token(&self.original.token))
        {return Err(E::ClaimChanged);}
        Ok(())
    }

    fn row_deadline(&self,row:&StoredJob,now:Timestamp)->R<Timestamp>{
        let mut deadline=self.policy.expires_at.min(row.lease.as_ref().ok_or(E::ClaimChanged)?.expires_at);
        if let Some(wall)=row.job.budget.max_wall{
            let elapsed=now.duration_since(row.submitted_at).max(row.job.usage.wall);
            let remaining=wall.saturating_sub(elapsed);
            if remaining<=SignedDuration::ZERO{return Err(E::Expired);}
            deadline=deadline.min(now.checked_add(remaining).map_err(|_|E::Expired)?);
        }
        if now>=deadline{return Err(E::Expired);}
        Ok(deadline)
    }

    #[cfg(unix)]
    fn check_bounded(&self,jobs:&JobStore,budget:&harw_job_store::bounded_source::SourceReadBudget,
        live:&mut dyn FnMut()->bool)->R<StoredJob>{
        const MAX_ROW:u64=1024*1024;
        const MAX_ROUTE:u64=64*1024;
        let result=(||{
            if self.store.upgrade().is_none_or(|owner|!std::ptr::eq(owner.as_ref(),jobs)){
                return Err(E::ForeignOwner);
            }
            let owner_live=self.owner_live.upgrade().filter(|v|v.load(Ordering::Acquire)).ok_or(E::Revoked)?;
            let store=self.source.upgrade().ok_or(E::Revoked)?;
            let mut gate=||{
                if !source_root_current(jobs.root(),&store){
                    owner_live.store(false,Ordering::Release);
                    return false;
                }
                owner_live.load(Ordering::Acquire) && Timestamp::now()<self.policy.expires_at && live()
            };
            let id=self.original.job.id.as_str();
            let held=store.lock_existing_source(id,budget,&mut gate).map_err(|_|E::InvalidSource)?;
            let mut locked=||{
                if !held.current(){
                    owner_live.store(false,Ordering::Release);
                    return false;
                }
                gate()
            };
            let row=store.read_bounded_record(id,MAX_ROW,budget,&mut locked)
                .map_err(|_|E::InvalidSource)?.ok_or(E::ClaimChanged)?;
            self.validate_row(jobs,&row)?;
            let mut row_gate=||locked() && self.row_deadline(&row,Timestamp::now()).is_ok();
            // The bounded path is strictly a direct ordinary source. An
            // existing approval or route is not an implicit authorization.
            for kind in [WORK_DRIVER_LAUNCHES,WORK_DRIVER_PERSONAL_ROUTES,APPROVALS_KIND]{
                if store.read_bounded_sidecar(kind,id,MAX_ROUTE,budget,&mut row_gate)
                    .map_err(|_|E::InvalidSource)?.is_some(){return Err(E::ClaimChanged);}
            }
            let fresh=store.read_bounded_record(id,MAX_ROW,budget,&mut row_gate)
                .map_err(|_|E::InvalidSource)?.ok_or(E::ClaimChanged)?;
            if fresh!=row{return Err(E::ClaimChanged);}
            budget.check(&mut row_gate).map_err(|_|E::InvalidSource)?;
            Ok(row)
        })();
        if result.is_err(){budget.retire();}
        result
    }

    #[cfg(unix)]
    fn matches_issued(&self,jobs:&JobStore,issued:&IssuedWorkerClaim)->bool{
        issued.claim_for(jobs)==Some(&self.original)
            && self.source.upgrade().is_some_and(|source|Arc::ptr_eq(&source,&issued.source))
            && self.owner_live.upgrade().is_some_and(|live|Arc::ptr_eq(&live,&issued.startup_live))
    }
}

/// A prospective local review presented once through the actual human
/// decision surface; never reconstruct from a job row or old turn approval.
#[must_use]
pub struct PendingJobOwnedPolicy {
    binding: Binding,
    request: ItemId,
    digest: ContentDigest,
}

/// Trust boundary: the host supplies the authenticated human principal and
/// tenant/workspace from its current connection and the real reviewed
/// request/digest. No model or deserialized principal can answer this.
pub struct JobOwnedPolicyResponse<'a> {
    pub request: &'a ItemId,
    pub digest: ContentDigest,
    pub decision: ReviewDecision,
    pub principal: &'a Principal,
    pub tenant: &'a TenantId,
    pub workspace: &'a WorkspaceId,
}

impl JobStore {
    /// Prepare one bounded local policy for the original issued Worker claim,
    /// not an approval. A second request for the same attempt is refused.
    /// No source scan, lease renewal, durable change or inference occurs.
    pub fn prepare_job_owned_policy(&self, issued: &IssuedWorkerClaim,
        policy: JobOwnedReviewPolicy) -> R<PendingJobOwnedPolicy> {
        let original = issued.claim_for(self).ok_or(E::ForeignOwner)?;
        let now = Timestamp::now();
        let latest = now.checked_add(SignedDuration::from_secs(3600)).map_err(|_|E::InvalidDeclaration)?;
        if !policy.valid() || policy.work != original.job.id
            || issued.job_policy_scope != Some(policy.scope_commitment)
            || policy.epoch != original.lease.epoch
            || policy.attempt != original.job.attempts.checked_add(1).ok_or(E::InvalidDeclaration)?
            || policy.expires_at <= now || policy.expires_at > latest
        { return Err(E::InvalidDeclaration); }
        let binding = Binding {
            store:issued.store.clone(),source:Arc::downgrade(&issued.source),owner_live:Arc::downgrade(&issued.startup_live),
            original: original.clone(), policy,
        };
        binding.check(self)?;
        let request = ItemId::new();
        let digest = ContentDigest::of(&serde_json::to_vec(&(
            "harw.job-owned-policy-review/v1",&request,&binding.policy,
            original.token.endpoint_commitment(),
        )).map_err(|_|E::InvalidDeclaration)?);
        issued.job_policy_taken.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire)
            .map_err(|_|E::AlreadyPrepared)?;
        Ok(PendingJobOwnedPolicy { binding, request, digest })
    }
}

impl PendingJobOwnedPolicy {
    pub fn request(&self)->&ItemId { &self.request }
    pub fn digest(&self)->ContentDigest { self.digest }
    pub fn notice(&self)->Option<String> { self.binding.policy.notice() }
    pub fn policy(&self)->&JobOwnedReviewPolicy { &self.binding.policy }
    pub fn matches_scope(&self,tenant:&TenantId,workspace:&WorkspaceId)->bool{
        self.binding.original.scope.tenant()==tenant && self.binding.original.scope.workspace()==workspace
    }
    /// An installed product mount may only display a pending declaration
    /// matching that exact compiler-linked identity and invocation ceiling.
    pub fn matches_product(&self,asset:ContentDigest,release:ContentDigest,partition:ContentDigest,
        max_millis:u32)->bool{
        let policy=&self.binding.policy;
        policy.asset==asset && policy.release==release && policy.partition==partition
            && policy.purpose==harw_types::job_owned_review::JobOwnedReviewPurpose::EncodeCommandEvidenceV1
            && policy.max_millis_each<=max_millis
    }


    /// Consume the exact pending review only at the independently
    /// authenticated local TUI ingress. The human must explicitly approve
    /// this entire bounded policy once. No UI, model or generic tool is
    /// installed here; approval cannot be synthesized from a digest alone.
    pub fn resolve(self, jobs: &JobStore, response: JobOwnedPolicyResponse<'_>)
        -> R<ApprovedJobOwnedPolicy> {
        if response.request != &self.request || response.digest != self.digest {
            return Err(E::ReviewMismatch);
        }
        if response.decision != ReviewDecision::ApprovedOnce
            || !self.binding.allows_human(response.principal,response.tenant,response.workspace)
        {return Err(E::Denied);}
        self.binding.check(jobs)?;
        let remaining_calls=self.binding.policy.max_calls;
        let remaining_millis=self.binding.policy.max_total_millis;
        Ok(ApprovedJobOwnedPolicy{binding:self.binding,review_digest:self.digest,
            remaining_calls,remaining_millis,cognition_taken:false,revoked:Arc::new(AtomicBool::new(false))})
    }
}

/// In-process, non-clone policy owner. No permission to execute a model,
/// modify a Goal, call a tool or persist automatically follows from this.
#[must_use]
pub struct ApprovedJobOwnedPolicy {
    binding: Binding,
    review_digest: ContentDigest,
    remaining_calls: u16,
    remaining_millis: u32,
    cognition_taken: bool,
    revoked: Arc<AtomicBool>,
}

/// Can only revoke; never mint or enlarge an approval.
pub struct JobOwnedPolicyRevocation(Weak<AtomicBool>);
impl JobOwnedPolicyRevocation {
    pub fn revoke(&self) {
        if let Some(flag)=self.0.upgrade() {flag.store(true,Ordering::Release);}
    }
}

impl ApprovedJobOwnedPolicy {
    pub fn review_digest(&self)->ContentDigest { self.review_digest }
    pub fn revocation(&self)->JobOwnedPolicyRevocation {
        JobOwnedPolicyRevocation(Arc::downgrade(&self.revoked))
    }
    pub fn remaining(&self)->(u16,u32) { (self.remaining_calls,self.remaining_millis) }
    pub fn cognition_remaining(&self)->bool { self.binding.policy.cognition_followup.is_some() && !self.cognition_taken && !self.revoked.load(Ordering::Acquire) }

    /// Descriptive exact-owner check before consuming a pool slot or budget.
    /// Full row and physical source readback remain mandatory on reservation.
    pub fn matches_issued(&self,jobs:&JobStore,issued:&IssuedWorkerClaim)->bool{
        !self.revoked.load(Ordering::Acquire) && self.binding.matches_issued(jobs,issued)
    }

    /// Consume one policy invocation and its entire requested wall allowance
    /// before the host scans source or starts a model. A failed operation
    /// cannot refund the work. The mutable borrow allows only one active
    /// job-local reservation; a separate linked host pool is still required.
    pub fn reserve(&mut self,jobs:&JobStore,max_millis:u32)->R<JobOwnedPolicyReservation<'_>> {
        if self.revoked.load(Ordering::Acquire) {return Err(E::Revoked);}
        if self.remaining_calls==0 || max_millis==0
            || max_millis>self.remaining_millis || max_millis>self.binding.policy.max_millis_each
        {return Err(E::Exhausted);}
        let row=self.binding.check(jobs)?;
        let now=Timestamp::now();
        let deadline=self.binding.row_deadline(&row,now)?;
        let duration=Duration::from_millis(u64::from(max_millis))
            .min(Duration::try_from(deadline.duration_since(now)).map_err(|_|E::Expired)?);
        let allowed_millis = u32::try_from(duration.as_millis()).map_err(|_|E::Expired)?;
        if allowed_millis==0 {return Err(E::Expired);}
        let monotonic=Instant::now().checked_add(duration).ok_or(E::Expired)?;
        self.remaining_calls-=1;
        self.remaining_millis-=max_millis;
        Ok(JobOwnedPolicyReservation{owner:self,max_millis:allowed_millis,deadline,monotonic,
            attempted:false,selected:None})
    }

    /// A separate, source-accounted Unix invocation. Charge the approved
    /// call and requested wall ceiling BEFORE opening or reading source.
    /// No failed read, short budget, contention or rejection refunds it.
    #[cfg(unix)]
    pub fn reserve_bounded(&mut self,jobs:&JobStore,max_millis:u32)
        ->R<BoundedJobOwnedPolicyReservation<'_>>{
        self.reserve_bounded_with_live(jobs,max_millis,||true)
    }

    /// The actual worker supplies its independent cancellation gate.
    #[cfg(unix)]
    pub fn reserve_bounded_with_live(&mut self,jobs:&JobStore,max_millis:u32,mut external:impl FnMut()->bool)
        ->R<BoundedJobOwnedPolicyReservation<'_>>{
        use harw_job_store::bounded_source::SourceReadBudget;
        if !external(){return Err(E::Revoked);}
        if self.revoked.load(Ordering::Acquire)
            || self.binding.owner_live.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
        {return Err(E::Revoked);}
        if self.binding.store.upgrade().is_none_or(|v|!std::ptr::eq(v.as_ref(),jobs)){
            return Err(E::ForeignOwner);
        }
        if self.remaining_calls==0 || max_millis==0
            || max_millis>self.remaining_millis || max_millis>self.binding.policy.max_millis_each
        {return Err(E::Exhausted);}
        let now=Timestamp::now();
        let start=Instant::now();
        let deadline=self.binding.policy.expires_at.min(
            now.checked_add(SignedDuration::from_millis(i64::from(max_millis))).map_err(|_|E::Expired)?);
        if now>=deadline{return Err(E::Expired);}
        let window=Duration::try_from(deadline.duration_since(now)).map_err(|_|E::Expired)?;
        let monotonic=start.checked_add(window).ok_or(E::Expired)?;
        let budget=SourceReadBudget::new(u64::from(self.binding.policy.max_source_bytes))
            .ok_or(E::InvalidDeclaration)?;
        self.remaining_calls-=1;
        self.remaining_millis-=max_millis;
        let row=self.binding.check_bounded(jobs,&budget,&mut ||
            bounded_live(&self.binding,&self.revoked,deadline,monotonic) && external())?;
        let now=Timestamp::now();
        let deadline=deadline.min(self.binding.row_deadline(&row,now)?);
        let remaining=Duration::try_from(deadline.duration_since(now)).map_err(|_|E::Expired)?;
        let monotonic=monotonic.min(Instant::now().checked_add(remaining).ok_or(E::Expired)?);
        if !bounded_live(&self.binding,&self.revoked,deadline,monotonic){return Err(E::Expired);}
        if !external(){return Err(E::Revoked);}
        Ok(BoundedJobOwnedPolicyReservation{owner:self,row,budget,deadline,monotonic,
            first_observed:false,attempted:false,selected:None,readback_observed:false,finished:false,
            probe_live:Arc::new(AtomicBool::new(true))})
    }
}

/// A consumed, move-only follow-up allowance, obtained only after the
/// exact bounded encoder readback and an explicitly approved second
/// stage. No source scanning or model authority. The linked cognitive
/// owner must compare its actual paired payload and reserve a real slot
/// before consuming this allowance for execution.
#[cfg(unix)]
#[must_use]
pub struct PreparedCognitionFollowup {
    binding:Binding,
    revoked:Arc<AtomicBool>,
    request:JobOwnedCognitionRequest,
}

#[cfg(unix)]
fn cognition_current(binding:&Binding,revoked:&AtomicBool,request:&JobOwnedCognitionRequest,
    jobs:&JobStore,issued:&IssuedWorkerClaim,external:&mut dyn FnMut()->bool)->R<StoredJob>{
    if revoked.load(Ordering::Acquire) || !external(){return Err(E::Revoked);}
    if !binding.matches_issued(jobs,issued){return Err(E::ForeignOwner);}
    let row=binding.check(jobs)?;
    if row.revision!=request.encoder_review.source.job_revision
        || binding.original.token.endpoint_commitment()!=request.encoder_review.source.lease_commitment{
        return Err(E::ClaimChanged);
    }
    if revoked.load(Ordering::Acquire) || !external(){return Err(E::Revoked);}
    Ok(row)
}

#[cfg(unix)]
impl PreparedCognitionFollowup{
    pub fn request(&self)->&JobOwnedCognitionRequest{&self.request}

    /// Consume the one already charged follow-up; no retry on failed
    /// control check. The ceiling narrows to the current job/lease wall,
    /// never extends the original pipeline expiry.
    pub fn reserve(self,jobs:&JobStore,issued:&IssuedWorkerClaim,request:&JobOwnedCognitionRequest,
        mut external:impl FnMut()->bool)->R<CognitionFollowupReservation>{
        if request!=&self.request{return Err(E::ReviewMismatch);}
        let row=cognition_current(&self.binding,&self.revoked,request,jobs,issued,&mut external)?;
        let now=Timestamp::now();
        let limit=now.checked_add(SignedDuration::from_millis(i64::from(request.max_millis))).map_err(|_|E::Expired)?;
        let deadline=self.binding.row_deadline(&row,now)?.min(limit);
        let window=Duration::try_from(deadline.duration_since(now)).map_err(|_|E::Expired)?;
        if window.is_zero(){return Err(E::Expired);}
        let monotonic=Instant::now().checked_add(window).ok_or(E::Expired)?;
        if !external(){return Err(E::Revoked);}
        Ok(CognitionFollowupReservation{binding:self.binding,revoked:self.revoked,
            request:self.request,deadline,monotonic,phase:Arc::new(AtomicBool::new(true))})
    }
}

/// One bounded second-stage accounting fence; not a linked product or
/// model executor. No raw source, read budget, grant or job state change.
#[cfg(unix)]
#[must_use]
pub struct CognitionFollowupReservation{
    binding:Binding,
    revoked:Arc<AtomicBool>,
    request:JobOwnedCognitionRequest,
    deadline:Timestamp,
    monotonic:Instant,
    phase:Arc<AtomicBool>,
}
#[cfg(unix)]
impl CognitionFollowupReservation{
    pub fn deadline(&self)->Instant{self.monotonic}
    pub fn request(&self)->&JobOwnedCognitionRequest{&self.request}
    pub fn abort_probe(&self)->Arc<dyn Fn()->bool+Send+Sync>{
        let phase=Arc::downgrade(&self.phase);
        let owner=self.binding.owner_live.clone();
        let revoked=Arc::downgrade(&self.revoked);
        let (deadline,monotonic)=(self.deadline,self.monotonic);
        Arc::new(move||phase.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
            || owner.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
            || revoked.upgrade().is_none_or(|v|v.load(Ordering::Acquire))
            || Timestamp::now()>=deadline || Instant::now()>=monotonic)
    }
    /// Final control-plane readback after model cleanup. The actual model
    /// owner still checks the exact product, paired payload and typed output.
    pub fn finish(self,jobs:&JobStore,issued:&IssuedWorkerClaim,request:&JobOwnedCognitionRequest,
        mut external:impl FnMut()->bool)->R<()>{
        if request!=&self.request{return Err(E::ReviewMismatch);}
        let abort=self.abort_probe();
        if abort(){return Err(E::Revoked);}
        cognition_current(&self.binding,&self.revoked,request,jobs,issued,&mut external)?;
        if abort() || !external(){return Err(E::Revoked);}
        Ok(())
    }
}
#[cfg(unix)]
impl Drop for CognitionFollowupReservation{
    fn drop(&mut self){self.phase.store(false,Ordering::Release);}
}

/// A job-local accounting fence, not a resource pool or model grant.
#[must_use]
pub struct JobOwnedPolicyReservation<'a> {
    owner: &'a mut ApprovedJobOwnedPolicy,
    max_millis: u32,
    deadline: Timestamp,
    monotonic: Instant,
    attempted: bool,
    selected: Option<JobOwnedReview>,
}
impl JobOwnedPolicyReservation<'_> {
    pub fn source_limits(&self)->(u16,u32) {
        (self.owner.binding.policy.max_observations,self.owner.binding.policy.max_source_bytes)
    }
    pub fn deadline(&self)->Instant { self.monotonic }
    /// Fast lifetime check for a bounded source reader. A caller still needs
    /// current policy/source/lease readbacks before and after the operation.
    pub fn live(&self)->bool { self.ensure_live().is_ok() }
    fn ensure_live(&self)->R<()> {
        if self.owner.revoked.load(Ordering::Acquire)
            || self.owner.binding.owner_live.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
        {return Err(E::Revoked);}
        if Instant::now()>=self.monotonic || Timestamp::now()>=self.deadline {return Err(E::Expired);}
        Ok(())
    }

    /// Select exactly one descriptive source request after the independently
    /// bounded source read. `source` and `read_bytes` must originate from the
    /// actual retained-coverage reader, not model output; this function is
    /// not a source proof or model authorization by itself.
    pub fn select(&mut self,jobs:&JobStore,source:&JobOwnedReviewSource,read_bytes:u32)->R<JobOwnedReview> {
        if self.attempted {return Err(E::AlreadySelected);}
        self.attempted=true;
        self.ensure_live()?;
        let (_,max_bytes)=self.source_limits();
        if read_bytes==0 || read_bytes>max_bytes {return Err(E::InvalidSource);}
        let row=self.owner.binding.check(jobs)?;
        if source.job_revision!=row.revision
            || source.lease_commitment!=self.owner.binding.original.token.endpoint_commitment()
        {return Err(E::InvalidSource);}
        let review=self.owner.binding.policy.review_for_source(source,Timestamp::now(),self.max_millis)
            .ok_or(E::InvalidSource)?;
        self.ensure_live()?;
        self.selected=Some(review.clone());
        Ok(review)
    }

    /// The actual owner supplies the freshly rederived descriptor after
    /// inference and cleanup. A changed row, source, product, request or
    /// expired/revoked reservation cannot accept an advisory result.
    pub fn recheck_selected(&self,jobs:&JobStore,review:&JobOwnedReview,
        fresh:&JobOwnedReviewSource)->R<()> {
        self.ensure_live()?;
        if self.selected.as_ref()!=Some(review) || &review.source!=fresh {
            return Err(E::InvalidSource);
        }
        let row=self.owner.binding.check(jobs)?;
        if row.revision!=fresh.job_revision
            || fresh.lease_commitment!=self.owner.binding.original.token.endpoint_commitment()
        {return Err(E::InvalidSource);}
        self.ensure_live()
    }
}

#[cfg(unix)]
fn bounded_live(binding:&Binding,revoked:&AtomicBool,deadline:Timestamp,monotonic:Instant)->bool{
    if revoked.load(Ordering::Acquire) || Instant::now()>=monotonic || Timestamp::now()>=deadline{return false;}
    let (Some(owner),Some(source),Some(live))=
        (binding.store.upgrade(),binding.source.upgrade(),binding.owner_live.upgrade()) else{return false;};
    if !source_root_current(owner.root(),&source){
        live.store(false,Ordering::Release);
        return false;
    }
    live.load(Ordering::Acquire)
}

/// Owns a single policy-accounted cumulative source allowance and one exact
/// current claim snapshot. The host can lend it to the typed source reader,
/// but cannot reset the original allowance between observation, selection
/// and recheck. This is still NOT a linked model resource reservation or grant.
#[cfg(unix)]
#[must_use]
pub struct BoundedJobOwnedPolicyReservation<'a>{
    owner:&'a mut ApprovedJobOwnedPolicy,
    row:StoredJob,
    budget:harw_job_store::bounded_source::SourceReadBudget,
    deadline:Timestamp,
    monotonic:Instant,
    first_observed:bool,
    attempted:bool,
    selected:Option<JobOwnedReview>,
    readback_observed:bool,
    finished:bool,
    probe_live:Arc<AtomicBool>,
}
/// Non-serializable marker of the exact selected policy allocation, not
/// the selected descriptor or a model grant. Used to reject cross-
/// invocation readback even if the descriptive request is identical.
#[cfg(unix)]
pub struct BoundedPolicyStamp(harw_job_store::bounded_source::SourceReadBudgetMark);

#[cfg(unix)]
impl Drop for BoundedJobOwnedPolicyReservation<'_>{
    fn drop(&mut self){self.probe_live.store(false,Ordering::Release);}
}

#[cfg(unix)]
impl BoundedJobOwnedPolicyReservation<'_>{
    /// Cooperative native cancellation probe after exact source selection.
    /// No source files, row I/O, Cell budget, or strong owner on the engine
    /// thread. Physical currentness is still checked by the host at readback.
    /// Probe becomes permanently true on retirement, drop, completion,
    /// original worker revocation or either deadline.
    pub fn abort_probe(&self)->Option<Arc<dyn Fn()->bool+Send+Sync>>{
        if self.selected.is_none() || !self.live(){return None;}
        let phase=Arc::downgrade(&self.probe_live);
        let live=self.owner.binding.owner_live.clone();
        let revoked=Arc::downgrade(&self.owner.revoked);
        let (deadline,monotonic)=(self.deadline,self.monotonic);
        Some(Arc::new(move ||
            phase.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
            || live.upgrade().is_none_or(|v|!v.load(Ordering::Acquire))
            || revoked.upgrade().is_none_or(|v|v.load(Ordering::Acquire))
            || Timestamp::now()>=deadline || Instant::now()>=monotonic))
    }

    fn retire(&self){
        self.probe_live.store(false,Ordering::Release);
        self.budget.retire();
    }

    pub fn selected_stamp(&self)->Option<BoundedPolicyStamp>{
        (self.selected.is_some() && self.live()).then(||BoundedPolicyStamp(self.budget.mark()))
    }
    pub fn owns_stamp(&self,stamp:&BoundedPolicyStamp)->bool{
        self.selected.is_some() && self.live() && stamp.0.same_budget(&self.budget)
    }
    pub fn deadline(&self)->Instant{self.monotonic}
    pub fn used_source_bytes(&self)->u64{self.budget.used_bytes()}
    pub fn live(&self)->bool{
        !self.finished && self.budget.available()
            && bounded_live(&self.owner.binding,&self.owner.revoked,self.deadline,self.monotonic)
    }
    fn check_current(&mut self,jobs:&JobStore,external:&mut dyn FnMut()->bool)->R<()>{
        if !self.live() || !external(){self.retire();return Err(E::Revoked);}
        let binding=&self.owner.binding;
        let revoked=&self.owner.revoked;
        let deadline=self.deadline;
        let monotonic=self.monotonic;
        let fresh=match binding.check_bounded(jobs,&self.budget,&mut ||
            bounded_live(binding,revoked,deadline,monotonic) && external()){
            Ok(fresh)=>fresh,
            Err(error)=>{self.retire();return Err(error);}
        };
        if fresh!=self.row{self.retire();return Err(E::ClaimChanged);}
        Ok(())
    }
    /// Synchronously lend the original budget and exact pinned job to a
    /// trusted host source reader. Only one pre-selection and one post-
    /// selection observation are possible. The callback must not perform
    /// model or domain effects. A distinct product pool is still required.
    /// Returning an empty value, no charged reads, or a replacement budget
    /// retires this observation; the owner never accepts asserted bytes.
    pub fn observe<T>(&mut self,jobs:&JobStore,issued:&IssuedWorkerClaim,
        read:impl FnOnce(&StoredJob,usize,&harw_job_store::bounded_source::SourceReadBudget,
            &mut dyn FnMut()->bool)->Option<T>)->R<T>{
        self.observe_with_live(jobs,issued,&mut ||true,read)
    }

    pub fn observe_with_live<T>(&mut self,jobs:&JobStore,issued:&IssuedWorkerClaim,
        external:&mut dyn FnMut()->bool,
        read:impl FnOnce(&StoredJob,usize,&harw_job_store::bounded_source::SourceReadBudget,
            &mut dyn FnMut()->bool)->Option<T>)->R<T>{
        if self.finished || (self.selected.is_none() && (self.first_observed || self.attempted))
            || self.readback_observed
        {return Err(E::AlreadySelected);}
        if !self.owner.binding.matches_issued(jobs,issued){
            self.retire();return Err(E::ForeignOwner);
        }
        self.check_current(jobs,external)?;
        let mark=self.budget.mark();
        let binding=&self.owner.binding;
        let revoked=&self.owner.revoked;
        let deadline=self.deadline;
        let monotonic=self.monotonic;
        let value=read(&self.row,usize::from(binding.policy.max_observations),&self.budget,
            &mut ||bounded_live(binding,revoked,deadline,monotonic) && external());
        if !mark.advanced(&self.budget) || value.is_none(){
            self.retire();return Err(E::InvalidSource);
        }
        self.check_current(jobs,external)?;
        if self.selected.is_some(){self.readback_observed=true;}else{self.first_observed=true;}
        value.ok_or(E::InvalidSource)
    }
    /// Select a descriptive exact source after a typed reader has used this
    /// reservation. This deliberately does not accept a byte-count argument.
    /// The caller still has to supply the actual BoundedCommandCoverage
    /// descriptor; this lower-level policy API is not model authorization.
    pub fn select_source(&mut self,jobs:&JobStore,source:&JobOwnedReviewSource)->R<JobOwnedReview>{
        self.select_source_with_live(jobs,source,&mut ||true)
    }

    pub fn select_source_with_live(&mut self,jobs:&JobStore,source:&JobOwnedReviewSource,
        external:&mut dyn FnMut()->bool)->R<JobOwnedReview>{
        if self.attempted{return Err(E::AlreadySelected);}
        self.attempted=true;
        let selected=(||{
            if !self.first_observed{return Err(E::InvalidSource);}
            self.check_current(jobs,external)?;
            if source.job_revision!=self.row.revision
                || source.lease_commitment!=self.owner.binding.original.token.endpoint_commitment()
            {return Err(E::InvalidSource);}
            let now=Timestamp::now();
            let wall=Duration::try_from(self.deadline.duration_since(now)).map_err(|_|E::Expired)?;
            let remaining=self.monotonic.saturating_duration_since(Instant::now()).min(wall);
            let millis=u32::try_from(remaining.as_millis()).map_err(|_|E::Expired)?;
            self.owner.binding.policy.review_for_source(source,now,millis).ok_or(E::InvalidSource)
        })();
        match selected{
            Ok(review) if self.live() && external()=>{self.selected=Some(review.clone());Ok(review)}
            Ok(_)=>{self.retire();Err(E::Expired)}
            Err(error)=>{self.retire();Err(error)}
        }
    }

    /// Move the independently approved one-shot follow-up allowance only
    /// after this exact bounded selection has completed its final readback.
    /// Calling before recheck/with an encoder-only approval/with a foreign
    /// request cannot mint custody. A successful move consumes the separate
    /// stage even if later product/receiver/slot checks fail.
    pub fn take_cognition_followup(&mut self,jobs:&JobStore,issued:&IssuedWorkerClaim,
        request:JobOwnedCognitionRequest,mut external:impl FnMut()->bool)->R<PreparedCognitionFollowup>{
        if self.owner.cognition_taken{return Err(E::Exhausted);}
        if !self.finished || !self.readback_observed || self.selected.as_ref()!=Some(&request.encoder_review){
            return Err(E::InvalidSource);
        }
        if !self.owner.binding.policy.permits_cognition_request(&request,self.owner.review_digest,Timestamp::now()){
            return Err(E::Denied);
        }
        if Instant::now()>=self.monotonic || Timestamp::now()>=self.deadline{return Err(E::Expired);}
        let row=cognition_current(&self.owner.binding,&self.owner.revoked,&request,jobs,issued,&mut external)?;
        if row!=self.row{return Err(E::ClaimChanged);}
        self.owner.cognition_taken=true;
        Ok(PreparedCognitionFollowup{binding:self.owner.binding.clone(),revoked:self.owner.revoked.clone(),request})
    }

    /// One final exact post-selection source readback. A later source or
    /// different request cannot revive the spent invocation.
    pub fn recheck_selected(&mut self,jobs:&JobStore,review:&JobOwnedReview,fresh:&JobOwnedReviewSource)->R<()>{
        self.recheck_selected_with_live(jobs,review,fresh,&mut ||true)
    }

    pub fn recheck_selected_with_live(&mut self,jobs:&JobStore,review:&JobOwnedReview,
        fresh:&JobOwnedReviewSource,external:&mut dyn FnMut()->bool)->R<()>{
        if self.finished{return Err(E::AlreadySelected);}
        if !self.readback_observed || self.selected.as_ref()!=Some(review) || &review.source!=fresh{
            self.retire();return Err(E::InvalidSource);
        }
        self.check_current(jobs,external)?;
        self.finished=true;
        self.probe_live.store(false,Ordering::Release);
        Ok(())
    }
}
