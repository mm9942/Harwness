//! Local job review custody. These objects never persist or cross a process.
//! The policy describes a reviewed resource ceiling, not model authority.
//! The actual host must present the exact pending notice on an authenticated
//! ingress, reserve a verified linked product and enforce source-read limits.
use super::*;
use harw_types::job_owned_review::{JobOwnedReview, JobOwnedReviewPolicy, JobOwnedReviewSource};
use harw_types::{ItemId, ReviewDecision};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Weak;
use std::time::{Duration, Instant};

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

struct Binding {
    store: Weak<JobStore>,
    source:Weak<RecordStore<StoredJob>>,
    owner_live: Weak<AtomicBool>,
    original: JobClaim,
    policy: JobOwnedReviewPolicy,
}

impl Binding {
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
        if !direct || !matches!(&row.job.kind,harw_job_core::JobKind::Custom(kind) if kind=="work_driver")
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
            || jobs.job_owned_review_scope(&row).ok() != Some(self.policy.scope_commitment)
            || row.job.budget.check(&row.job.usage).is_err()
        { return Err(E::ClaimChanged); }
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
            || response.principal.kind()!=PrincipalKind::Human
            || response.principal.surface()!=IngressSurface::Tui
            || response.principal.tier()<PermissionTier::Operator
            || response.principal.id().trim().is_empty()
            || self.binding.original.scope.tenant()!=response.tenant
            || self.binding.original.scope.workspace()!=response.workspace
            || !matches!(self.binding.original.scope.submitter(),ApprovalActor::Operator{id}
                if id==response.principal.id())
        {return Err(E::Denied);}
        self.binding.check(jobs)?;
        let remaining_calls=self.binding.policy.max_calls;
        let remaining_millis=self.binding.policy.max_total_millis;
        Ok(ApprovedJobOwnedPolicy{binding:self.binding,review_digest:self.digest,
            remaining_calls,remaining_millis,revoked:Arc::new(AtomicBool::new(false))})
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
        let mut deadline=self.binding.policy.expires_at.min(row.lease.as_ref().ok_or(E::ClaimChanged)?.expires_at);
        if let Some(wall)=row.job.budget.max_wall {
            let elapsed=now.duration_since(row.submitted_at).max(row.job.usage.wall);
            let remaining=wall.saturating_sub(elapsed);
            if remaining<=SignedDuration::ZERO {return Err(E::Expired);}
            deadline=deadline.min(now.checked_add(remaining).map_err(|_|E::Expired)?);
        }
        if now>=deadline {return Err(E::Expired);}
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
