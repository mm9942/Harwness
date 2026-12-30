//! Live approval checks for a claimed WorkDriver. A checked turn may be
//! waiting on a provider while a different process edits its plan or goal.
//! Recheck before further dispatch, after verification and before success.
//! This does not grant publication, which remains a separate operator action.

use super::*;
use harw_core::{ToolCallAdmissionFuture, ToolCallMeter};
use harw_job_runtime::{JobState, StoredJob};

#[cfg(all(target_os="linux",feature="native-command-evidence"))]
use harw_types::ContentDigest;

#[cfg(all(target_os="linux",feature="native-command-evidence"))]
#[path = "job_worker_work_driver_policy_cycle.rs"]
mod job_policy_cycle;

const CHANGED: &str =
    "The approved WorkDriver target, launch or lease changed. Review the current revision.";

impl ParentClaimAccess {
    pub(super) fn check_goal_revision(
        &self,
        goal: &Goal,
        goals: &dyn GoalStore,
    ) -> Result<(), String> {
        let mut pin = self.goal_revision.lock().map_err(|_| CHANGED)?;
        if goal.status != harw_plan::GoalStatus::Active {
            return Err(CHANGED.into());
        }
        if let Some(expected) = *pin {
            return (goal.revision == expected)
                .then_some(())
                .ok_or_else(|| CHANGED.into());
        }
        let row = self.jobs.get(&self.token.work_id).map_err(|_| CHANGED)?;
        if has_admitted_launch(&row)
            && (!prepared_goal_is_current(&row, goals)
                || !goals
                    .current()
                    .is_ok_and(|latest| latest.revision == goal.revision && latest.id == goal.id))
        {
            return Err(CHANGED.into());
        }
        *pin = Some(goal.revision);
        Ok(())
    }
}

/// Reconstruct only the worker's already admitted local workspace binding,
/// and intersect its originating runtime ceiling with ReadWorkspace.
/// JobPlanNode's tenant alias is not an originating local entry. The
/// inherited plan ceiling must also permit read access to the same root.
#[cfg(target_os = "linux")]
fn review_workspace(scope:&harw_job_runtime::JobScope,cwd:&Path,
    ceiling:&harw_authority::SandboxSpec)->Option<harw_authority::SandboxSpec>{
    use harw_authority::{Permission,PermissionRequest};
    use harw_runtime::EntryKind;
    if !ceiling.permissions().contains(Permission::ReadWorkspace){return None;}
    [EntryKind::Tui,EntryKind::OneShot,EntryKind::McpServe,EntryKind::SessionHost]
        .into_iter().find_map(|entry|{
            let original=harw_runtime::root_sandbox(entry,cwd).ok()?;
            if original.workspace().tenant()!=scope.tenant()
                || original.workspace().workspace()!=scope.workspace()
                || original.workspace().canonical_root()!=ceiling.workspace().canonical_root()
                || !original.permissions().contains(Permission::ReadWorkspace){return None;}
            let read=original.restrict(&PermissionRequest::from_permissions([Permission::ReadWorkspace]));
            read.ensure_child_of(&original).ok()?;
            Some(read)
        })
}

#[cfg(target_os = "linux")]
struct JobReviewVerifierOwner {
    owner:crate::verify_sandbox::SandboxVerifier,
    sandbox:harw_authority::SandboxSpec,
}

pub(super) struct Gate {
    goals: Arc<StoreGoalAccess>,
    cwd: PathBuf,
    input: serde_json::Value,
    personal: bool,
    profile_review:Option<crate::job_worker::profile::ProfileReviewWitness>,
    #[cfg(target_os = "linux")]
    job_policy_review:Option<crate::job_worker::job_policy_owner::ReviewClaim>,
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    job_policy_cycle:std::sync::Mutex<job_policy_cycle::Cycle>,
    #[cfg(target_os = "linux")]
    review_verifier:Option<JobReviewVerifierOwner>,
}

impl Gate {
    pub(super) fn new(
        goals: Arc<StoreGoalAccess>,
        record: &StoredJob,
        cwd: &Path,
        personal: bool,
        profile_review:Option<crate::job_worker::profile::ProfileReviewWitness>,
        #[cfg(target_os = "linux")]
        job_policy_review:Option<crate::job_worker::job_policy_owner::ReviewClaim>,
        verifier_owner:Option<&crate::verify_sandbox::SandboxVerifier>,
    ) -> Arc<Self> {
        #[cfg(target_os = "linux")]
        let review_verifier=(||{
            if personal || goals.project.is_some(){return None;}
            let parent=goals.parent.as_ref()?;
            if !profile_review.as_ref()?.live_for(&parent.jobs,&parent.token,&parent.scope){return None;}
            let plan_services=goals.plan.as_ref()?;
            let sandbox=review_workspace(&parent.scope,cwd,plan_services.sandbox())?;
            let owner=verifier_owner?;
            let source=owner.retained_source(sandbox.workspace().canonical_root())?;
            if !source.matches_scope(parent.jobs.root().parent()?,sandbox.workspace().canonical_root()){return None;}
            Some(JobReviewVerifierOwner{owner:owner.clone(),sandbox})
        })();
        #[cfg(not(target_os = "linux"))]
        let _=verifier_owner;
        Arc::new(Self {
            goals,
            cwd: cwd.to_owned(),
            input: record.input.clone(),
            personal,
            profile_review,
            #[cfg(target_os = "linux")]
            job_policy_review,
            #[cfg(all(target_os="linux",feature="native-command-evidence"))]
            job_policy_cycle:std::sync::Mutex::new(job_policy_cycle::Cycle::default()),
            #[cfg(target_os = "linux")]
            review_verifier,
        })
    }

    /// Private review materialization also requires an authenticated local
    /// launch for ordinary work. Legacy plan jobs cannot supply that proof.
    pub(super) fn review_current(&self) -> Result<harw_types::ContentDigest, String> {
        self.current()?;
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row = parent.jobs.get(&parent.token.work_id).map_err(|_| CHANGED)?;
        // A valid launch is necessary for review. Even a second valid launch
        // must not inherit this turn. Neither launch approves a checkout patch.
        let binding = || parent.jobs.work_driver_launch_digest(&parent.token.work_id)
            .map_err(|_| CHANGED)?.ok_or(CHANGED);
        let before = binding()?;
        crate::chat_work_driver::require_active_binding(
            &parent.jobs, &self.cwd, &row, self.personal,
        )?;
        if binding()? != before {
            return Err(CHANGED.into());
        }
        Ok(before)
    }

    fn current(&self) -> Result<(), String> {
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row = parent
            .jobs
            .get(&parent.token.work_id)
            .map_err(|_| CHANGED)?;
        if *parent.control.cancellation().borrow()
            || row.job.state != JobState::Running
            || crate::chat_work_driver::remaining_wall(&row).is_zero()
            || row.scope != parent.scope
            || row.input != self.input
            || row.lease_epoch != parent.token.epoch
            || row.lease.as_ref().is_none_or(|lease| {
                !lease.matches_token(&parent.token) || lease.is_expired(Timestamp::now())
            })
        {
            return Err(CHANGED.into());
        }
        if self.personal
            || has_admitted_launch(&row)
            || parent
                .jobs
                .work_driver_launch_digest(&row.job.id)
                .map_err(|_| CHANGED)?
                .is_some()
        {
            crate::chat_work_driver::require_active_binding(
                &parent.jobs,
                &self.cwd,
                &row,
                self.personal,
            )?;
        }
        match WorkDriverRunInput::from_job(&row).map_err(|_| CHANGED)? {
            WorkDriverRunInput::Plan(input) => {
                let plan = self
                    .goals
                    .plan(Some(&input.target.plan_id))?
                    .ok_or(CHANGED)?;
                input.validate_snapshot(&plan)?;
                self.goals.require_plan_unbound(&plan)
            }
            WorkDriverRunInput::Goal(input) => {
                let goal = self.goals.goal(&input.goal_id)?;
                if input.prerequisites.is_some() {
                    // This is a read under the plan lock only. The upstream
                    // tool permit can already hold the live parent lease.
                    let services = self.goals.plan.as_ref().ok_or(CHANGED)?;
                    let scoped = ScopedPlanStore::new(services.plan(), input.tenant.clone());
                    let view = harw_plan::PlanStore::reconcile_parent_progress(
                        &scoped,
                        &parent_admission(&input, &row.job.id)?,
                    )
                    .map_err(|_| CHANGED)?;
                    reconciled_round_binding(&input, &goal, &view)?;
                    if !harw_ops::work_driver::confirmed_work_plan(&scoped, view.plan()) {
                        return Err(CHANGED.into());
                    }
                    return Ok(());
                }
                let plan = match input.plan_id.as_deref() {
                    Some(id) => Some(self.goals.plan(Some(id))?.ok_or(CHANGED)?),
                    None => None,
                };
                check_admitted_plan_revision(&input, plan.as_ref())
            }
        }
    }

    /// Keep filesystem work off the worker's single-thread reactor. No
    /// model-facing error includes a goal, path, sidecar or approval value.
    pub(super) async fn validate(self: &Arc<Self>) -> Result<(), String> {
        let gate = Arc::clone(self);
        tokio::task::spawn_blocking(move || gate.current())
            .await
            .map_err(|_| CHANGED)?
            .map_err(|_| CHANGED.to_owned())
    }

    pub(super) fn provider(
        self: &Arc<Self>,
        inner: Arc<dyn ModelProvider>,
    ) -> Arc<dyn ModelProvider> {
        Arc::new(Provider {
            gate: Arc::clone(self),
            inner,
        })
    }

    pub(super) fn meter(self: &Arc<Self>, inner: Arc<dyn ToolCallMeter>) -> Arc<dyn ToolCallMeter> {
        Arc::new(Meter {
            gate: Arc::clone(self),
            inner,
        })
    }

    pub(super) fn verifier<'a>(
        self: &Arc<Self>,
        inner: &'a dyn VerificationRunner,
    ) -> Verifier<'a> {
        Verifier {
            gate: Arc::clone(self),
            inner,
            #[cfg(all(target_os="linux",feature="native-command-evidence"))]
            pump:job_policy_cycle::Pump::default(),
        }
    }
}

struct Provider {
    gate: Arc<Gate>,
    inner: Arc<dyn ModelProvider>,
}

impl ModelProvider for Provider {
    fn respond<'a>(&'a self, request: harw_core::ModelRequest) -> harw_core::ModelFuture<'a> {
        Box::pin(async move {
            self.gate
                .validate()
                .await
                .map_err(harw_core::ModelError::RequestFailed)?;
            let response = self.inner.respond(request).await?;
            // Usage has been recorded by the inner budgeted provider. Do not
            // expose stale tool requests to the turn loop after a live edit.
            self.gate
                .validate()
                .await
                .map_err(harw_core::ModelError::RequestFailed)?;
            Ok(response)
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        self.inner.pinned_model_id()
    }
    fn pinned_provider_id(&self) -> Option<String> {
        self.inner.pinned_provider_id()
    }
    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }
}

struct Meter {
    gate: Arc<Gate>,
    inner: Arc<dyn ToolCallMeter>,
}

impl ToolCallMeter for Meter {
    fn admit_tool_call<'a>(&'a self, tool: &'a str) -> ToolCallAdmissionFuture<'a> {
        Box::pin(async move {
            self.gate.validate().await?;
            let held = self.inner.admit_tool_call(tool).await?;
            self.gate.validate().await?;
            Ok(held)
        })
    }
}

pub(super) struct Verifier<'a> {
    gate: Arc<Gate>,
    inner: &'a dyn VerificationRunner,
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    pump:job_policy_cycle::Pump,
}

impl Verifier<'_>{
    pub(super) async fn finish_policy(&self){
        #[cfg(all(target_os="linux",feature="native-command-evidence"))]
        {
            self.pump.stop();
            if let Ok(mut cycle)=self.gate.job_policy_cycle.lock(){cycle.close();}
            self.pump.join().await;
        }
    }
}

use harw_ops::work_driver::observations::{Source, claimed_history, effective_driver};

impl Gate {
    /// Visit the original issuer with the actual retained verifier owner
    /// and exact read-only workspace. The same allocation is kept by the
    /// Gate; an alternate coordinator or a fallback runner cannot be used.
    /// The result is not allowed to borrow any of the scoped source views.
    #[cfg(target_os = "linux")]
    pub(super) fn visit_job_review_sources<T>(&self,
        visit:impl for<'a> FnOnce(&'a harw_session_store::job_store::IssuedWorkerClaim,
            &'a harw_authority::SandboxSpec,&'a harw_plan_bridge::verify_exec::RetainedVerifierSource<'a>,
            &'a dyn Fn()->bool)->T)->Option<T>{
        if self.personal || self.goals.project.is_some(){return None;}
        let parent=self.goals.parent.as_ref()?;
        let bound=self.review_verifier.as_ref()?;
        let workspace=bound.sandbox.workspace().canonical_root();
        let home=parent.jobs.root().parent()?;
        let (_,_,revision)=self.goals.physical_review_stores(workspace)?;
        let verifier=bound.owner.retained_source(workspace)?;
        self.profile_review.as_ref()?.visit(&parent.jobs,&parent.token,&parent.scope,|issued,owner_live|{
            let live=||owner_live() && !*parent.control.cancellation().borrow()
                && parent.goal_revision.lock().ok().is_some_and(|pin|*pin==Some(revision))
                && verifier.matches_scope(home,workspace);
            if !live(){return None;}
            let result=visit(issued,&bound.sandbox,&verifier,&live);
            live().then_some(result)
        }).flatten()
    }

    /// Optional exact mount visitor, inside the actual physical issuer and
    /// verifier custody. No Arc mount leaves the operation; no default path
    /// inherits it. A future deterministic declaration may only publish
    /// while this visitor is live; nothing starts a model here.
    #[cfg(target_os = "linux")]
    #[allow(dead_code)]
    pub(super) fn visit_job_policy_mount<T>(&self,
        visit:impl for<'a> FnOnce(&'a crate::job_worker::job_policy_owner::Review,
            &'a harw_session_store::job_store::IssuedWorkerClaim,
            &'a harw_authority::SandboxSpec,
            &'a harw_plan_bridge::verify_exec::RetainedVerifierSource<'a>,
            &'a dyn Fn()->bool)->T)->Option<T>{
        let parent=self.goals.parent.as_ref()?;
        let mounted=self.job_policy_review.as_ref()?;
        self.visit_job_review_sources(|issuer,sandbox,verifier,live|
            mounted.visit(&parent.jobs,issuer,live,|owner,mount_live|
                visit(owner,issuer,sandbox,verifier,mount_live))).flatten()
    }

    /// Explicit nomination of one already linked command-evidence product.
    /// No default call path invokes it. The host chooses bounds; the live
    /// normal worker supplies the target and actual physical claim/mount.
    /// Run on the blocking worker lane, never inside a job mutation lock.
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    #[allow(dead_code)]
    pub(super) fn nominate_job_owned_command(
        &self,expected:harw_ops::work_driver::observations::JobOwnedPolicyTarget,
    )->Result<crate::native_advisory::job_owned_command::CommandPolicyNomination,
        harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal>{
        use crate::native_advisory::job_owned_command::{CommandPolicyNomination,SelectedCommandProduct};
        use harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal as E;
        let parent=self.goals.parent.as_ref().ok_or(E::InvalidSource)?;
        self.visit_job_policy_mount(|owner,issued,_,_,live|{
            // Product and configured limits come from the physical service
            // owner, never from parameters supplied by an agent/job/model.
            let mounted=owner.command_product().ok_or(E::InvalidDeclaration)?;
            let selected=SelectedCommandProduct::new(mounted.pool.product()).ok_or(E::InvalidDeclaration)?;
            let limits=mounted.limits;
            let row=parent.jobs.get(&parent.token.work_id).map_err(|_|E::ClaimChanged)?;
            // This is the ordinary deterministic Goal/Plan view, not a
            // model read or the optional policy's bounded history scan.
            let target=self.observation_source().map_err(|_|E::InvalidSource)?
                .job_owned_policy_target().ok_or(E::InvalidSource)?;
            if target!=expected || !live() || parent.goal_revision.lock().ok().is_none_or(|pin|*pin!=Some(target.goal_revision())){
                return Err(E::Revoked);
            }
            let policy=selected.policy(&parent.jobs,issued,&row,target,limits,Timestamp::now())
                .ok_or(E::InvalidDeclaration)?;
            let pending=parent.jobs.prepare_job_owned_policy(issued,policy.clone())?;
            let digest=pending.digest();
            if !live(){return Err(E::Revoked);}
            let ticket=owner.publish(pending)?;
            // Recheck the exact target and current original owner after
            // publication. Failure drops the one-shot ticket; never retry
            // a consumed attempt or reuse a previous product decision.
            if !live() || self.observation_source().ok().and_then(|s|s.job_owned_policy_target())!=Some(target){
                return Err(E::ClaimChanged);
            }
            CommandPolicyNomination::new(&mounted.pool,selected,policy,digest,ticket).ok_or(E::ReviewMismatch)
        }).ok_or(E::Revoked)?
    }

    /// Execute only the exact approved worker ticket against its original
    /// configured product pool and concrete source owners. No default
    /// trigger, no source/target or model chosen by job arguments. Call on
    /// the blocking worker lane. The nominal result is advisory only.
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    #[allow(dead_code)]
    pub(super) fn encode_job_owned_command(
        &self,approved:&mut crate::native_advisory::job_owned_command::ApprovedCommandPolicy,
        max_millis:u32,
        stopped:Arc<dyn Fn()->bool+Send+Sync>,
    )->Result<crate::native_advisory::job_owned_command::CommandPolicyEncoding,
        crate::native_advisory::job_owned_command::CommandPolicyError>{
        use harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal as E;
        let parent=self.goals.parent.as_ref().ok_or(E::InvalidSource)?;
        let mount=self.job_policy_review.as_ref().ok_or(E::Revoked)?;
        let cancellation=parent.control.cancellation();
        let mount_abort=mount.abort_probe();
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(move||
            *cancellation.borrow() || cancellation.has_changed().is_err() || mount_abort() || stopped());
        self.visit_job_policy_mount(|owner,issued,sandbox,verifier,live|{
            if !live() || abort(){return Err(E::Revoked.into());}
            let mounted=owner.command_product().ok_or(E::Revoked)?;
            let source_abort=abort.clone();
            mounted.pool.encode(approved,&parent.jobs,issued,max_millis,abort.clone(),|reservation|
                self.prepare_job_owned_command_review(reservation,issued,sandbox,verifier,
                    move||!source_abort()))
        }).ok_or(E::Revoked)?
    }

    /// Control-plane currentness at advisory enqueue and receive; a match
    /// does not reconfirm historical command coverage or authorize effects.
    /// No new model, unbounded evidence scan, or synthetic source.
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    fn command_signal_current(&self,selected:&harw_types::job_owned_review::JobOwnedReviewSource)->bool{
        let Some(parent)=self.goals.parent.as_ref() else{return false;};
        if self.current().is_err(){return false;}
        self.visit_job_policy_mount(|_,issued,_,_,live|{
            let Some(claim)=issued.claim_for(&parent.jobs) else{return false;};
            if claim.token.work_id!=selected.work || claim.token.epoch!=selected.epoch
                || claim.token.endpoint_commitment()!=selected.lease_commitment {return false;}
            let target=self.observation_source().ok().and_then(|source|source.job_owned_policy_target());
            if !target.is_some_and(|target|target.commitment()==selected.target_commitment
                && target.goal_revision()==selected.goal_revision && target.plan_revision()==selected.plan_revision){
                return false;
            }
            live() && parent.jobs.check_live_claim_snapshot(&parent.token,|row|
                row.revision==selected.job_revision && row.scope==parent.scope
                && row.job.attempts.checked_add(1)==Some(selected.attempt)
                && parent.jobs.job_owned_review_scope(row).ok()==Some(selected.scope_commitment)
                && row.job.budget.check(&row.job.usage).is_ok()
                && !*parent.control.cancellation().borrow()
            ).unwrap_or(false)
        }).unwrap_or(false)
    }

    /// Policy preparation may visit the issuer without obtaining raw
    /// verifier data, but cannot prepare it for an absent source owner.
    #[cfg(target_os = "linux")]
    pub(super) fn visit_job_review_issuer<T>(&self,
        visit:impl for<'a> FnOnce(&'a harw_session_store::job_store::IssuedWorkerClaim,&'a dyn Fn()->bool)->T)
        ->Option<T>{
        self.visit_job_review_sources(|issuer,_,_,live|visit(issuer,live))
    }

    /// Optional host boundary for the separately approved direct job-owned
    /// model lane. It uses only the actual worker's retained stores and the
    /// revision pin established by the ordinary deterministic gate. No
    /// generic source, in-turn grant or fabricated Goal/Plan is accepted.
    /// A caller must still supply the original physical issued worker and
    /// separate live policy reservation; this is not model activation.
    #[cfg(target_os = "linux")]
    pub(super) fn prepare_job_owned_command_review<'a,'v:'a>(
        &'a self,
        reservation:&mut harw_session_store::job_store::job_owned_policy::BoundedJobOwnedPolicyReservation<'_>,
        issued:&'a harw_session_store::job_store::IssuedWorkerClaim,
        sandbox:&'a harw_authority::SandboxSpec,
        verifier:&'a harw_plan_bridge::verify_exec::RetainedVerifierSource<'v>,
        fast_live:impl Fn()->bool+'a,
    )->Result<harw_ops::work_driver::observations::StoreBoundCommandReview<'a,'v,impl FnMut()->bool+'a>,
        harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal>{
        use harw_session_store::job_store::job_owned_policy::JobOwnedPolicyRefusal as E;
        if self.personal{return Err(E::InvalidSource);}
        let parent=self.goals.parent.as_ref().ok_or(E::InvalidSource)?;
        let claim=issued.claim_for(&parent.jobs).ok_or(E::ForeignOwner)?;
        if claim.token!=parent.token || claim.scope!=parent.scope{return Err(E::ForeignOwner);}
        let proof=self.profile_review.as_ref().ok_or(E::ForeignOwner)?;
        if !proof.matches_issued(&parent.jobs,&parent.token,&parent.scope,issued){
            return Err(E::ForeignOwner);
        }
        let actual=self.review_verifier.as_ref().ok_or(E::InvalidSource)?;
        if !std::ptr::eq(&actual.sandbox,sandbox){return Err(E::ForeignOwner);}
        let workspace=actual.sandbox.workspace().canonical_root();
        let home=parent.jobs.root().parent().ok_or(E::InvalidSource)?;
        let source=actual.owner.retained_source(workspace).ok_or(E::InvalidSource)?;
        if !source.same_owner(verifier) || !source.matches_scope(home,workspace){
            return Err(E::ForeignOwner);
        }
        let (goals,plans,revision)=self.goals.physical_review_stores(workspace)
            .ok_or(E::InvalidSource)?;
        // Do not call Gate.current() here: it would perform unbounded IO
        // inside the optional policy's read window. This predicate checks
        // only already established local control, while the actual stores
        // and original job owner are validated by the bounded source path.
        let live=move || fast_live() && !*parent.control.cancellation().borrow()
            && proof.live_for(&parent.jobs,&parent.token,&parent.scope)
            && parent.goal_revision.lock().ok().is_some_and(|pin|*pin==Some(revision));
        harw_ops::work_driver::observations::prepare_store_bound_command_review(
            reservation,&parent.jobs,issued,goals,plans,revision,sandbox,verifier,live)
    }

    // This read also runs under the final job lock. Only read the current
    // snapshots here. Never renew a lease or enter progress publication.
    fn observation_source(&self) -> Result<Source, String> {
        self.current()?;
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row = parent.jobs.get(&parent.token.work_id).map_err(|_| CHANGED)?;
        let wrapped = is_released_source_kind(&row.job.kind);
        if wrapped && !matches!(self.goals.project.as_deref(), Some(ProjectGuard::Released(_))) {
            return Err(CHANGED.into());
        }
        if let Some(project) = &self.goals.project { project.check()?; }
        let origin = match WorkDriverRunInput::from_job(&row).map_err(|_| CHANGED)? {
            WorkDriverRunInput::Plan(input) => {
                let plan = self.goals.plan(Some(&input.target.plan_id))?.ok_or(CHANGED)?;
                input.validate_snapshot(&plan)?;
                if wrapped { return Err(CHANGED.into()); }
                Source::capture(None, Some(&plan))
            }
            WorkDriverRunInput::Goal(input) => {
                let goal = self.goals.goal(&input.goal_id)?;
                if goal.tenant != input.tenant
                    || input.tenant.as_ref().is_some_and(|t| t != row.scope.tenant())
                    || !matches!(row.scope.submitter(), ApprovalActor::Operator { id }
                        if id == &input.requested_by)
                { return Err(CHANGED.into()); }
                let plan = match input.plan_id.as_deref() {
                    Some(id) => Some(self.goals.plan(Some(id))?.ok_or(CHANGED)?),
                    None => None,
                };
                if input.prerequisites.is_none() {
                    check_admitted_plan_revision(&input, plan.as_ref())?;
                } else {
                    let services = self.goals.plan.as_ref().ok_or(CHANGED)?;
                    let scoped = ScopedPlanStore::new(services.plan(), input.tenant.clone());
                    let view = harw_plan::PlanStore::reconcile_parent_progress(
                        &scoped, &parent_admission(&input, &row.job.id)?,
                    ).map_err(|_| CHANGED)?;
                    reconciled_round_binding(&input, &goal, &view)?;
                    if plan.as_ref().map(harw_plan::parent_progress::snapshot_digest)
                        .transpose().map_err(|_| CHANGED)?
                        != Some(harw_plan::parent_progress::snapshot_digest(view.plan()).map_err(|_| CHANGED)?)
                    { return Err(CHANGED.into()); }
                }
                let source = Source::capture(Some(&goal), plan.as_ref()).ok_or(CHANGED)?;
                if wrapped {
                    let plan = plan.as_ref().ok_or(CHANGED)?;
                    let services = self.goals.plan.as_ref().ok_or(CHANGED)?;
                    let scoped = ScopedPlanStore::new(services.plan(), input.tenant.clone());
                    source.bind_live_release(&row, &goal, plan, &scoped)
                } else { Some(source) }
            }
        };
        if let Some(project) = &self.goals.project { project.check()?; }
        origin.ok_or_else(|| CHANGED.into())
    }

    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    fn command_trigger_possible(&self)->bool{
        self.job_policy_review.as_ref().is_some_and(|mount|mount.command_available())
            && self.job_policy_cycle.lock().is_ok_and(|cycle|cycle.idle())
    }

    /// One deterministic arming point after a committed real observation,
    /// outside the journal mutation lock. No waiting for an answer or
    /// invoking a model. Optional review failure cannot fail ordinary work.
    #[cfg(all(target_os="linux",feature="native-command-evidence"))]
    fn note_command_policy_trigger(&self, before:&Source,
        report:&harw_plan_bridge::verify_exec::StepReport,event:Option<ContentDigest>,round:u32){
        if !self.command_trigger_possible(){return;}
        let Some(event)=event else{return;};
        let Some(target)=before.job_owned_policy_target() else{return;};
        let Some(observation)=report.native_command_observation() else{return;};
        let Some(trigger)=job_policy_cycle::Trigger::committed(Some(event),&observation,round) else{return;};
        if !self.job_policy_cycle.lock().is_ok_and(|mut cycle|cycle.begin(trigger)){return;}
        // This is a short blocking control operation, never a wait for a
        // human. Only the exact declared product/target can reach its inbox.
        let result=self.nominate_job_owned_command(target);
        if let Err(refusal)=&result{
            tracing::debug!(event=%trigger.event,round=trigger.round,reason=?trigger.reason,
                ?refusal,"optional job-owned policy nomination refused");
        }
        if let Ok(mut cycle)=self.job_policy_cycle.lock(){cycle.finish_prepare(trigger,result);}
    }

    fn persist_observation(&self, before: &Source, steps: &[VerificationStep],
        report: &harw_plan_bridge::verify_exec::StepReport, task: Option<&TaskId>, round: u32) -> Result<(), String>
    {
        if &self.observation_source()? != before { return Err(CHANGED.into()); }
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        #[cfg(all(target_os="linux",feature="native-command-evidence"))]
        let committed=std::cell::Cell::new(None);
        #[cfg(all(target_os="linux",feature="native-command-evidence"))]
        let trigger_possible=self.command_trigger_possible();
        before.record(steps, report, task, round, |payload| {
            let result=parent.jobs.append_effective_driver_observation(&parent.token, payload, effective_driver, |row| {
                if row.scope != parent.scope || row.input != self.input
                    || self.observation_source().as_ref().ok() != Some(before)
                {
                    return Err(harw_session_store::SessionStoreError::JobClaimChanged {
                        work_id: row.job.id.clone(),
                    });
                }
                if self.goals.project.as_ref().is_some_and(|p| p.check().is_err()) {
                    return Err(harw_session_store::SessionStoreError::JobClaimChanged {
                        work_id: row.job.id.clone(),
                    });
                }
                Ok(())
            }).map_err(|_| CHANGED.to_owned());
            #[cfg(all(target_os="linux",feature="native-command-evidence"))]
            if trigger_possible && result.is_ok(){committed.set(Some(ContentDigest::of(payload)));}
            result
        })?;
        if let Some(project) = &self.goals.project { project.check()?; }
        self.current()?;
        #[cfg(all(target_os="linux",feature="native-command-evidence"))]
        self.note_command_policy_trigger(before,report,committed.get(),round);
        Ok(())
    }

    fn current_checks(&self, goal: &Goal, plan: &Plan) -> Result<Option<Vec<HistoricalCheck>>, String> {
        self.current()?;
        let parent = self.goals.parent.as_ref().ok_or(CHANGED)?;
        let row = parent.jobs.get(&parent.token.work_id).map_err(|_| CHANGED)?;
        // Do not admit project releases to the direct model path. Their
        // history is available only through the session-bound status view.
        if is_released_source_kind(&row.job.kind) { return Ok(None); }
        let expected = Source::capture(Some(goal), Some(plan)).ok_or(CHANGED)?;
        if self.observation_source()? != expected { return Err(CHANGED.into()); }
        let (checks, _) = claimed_history(&parent.jobs, &row, &parent.token, goal, plan)
            .ok_or(CHANGED)?;
        if self.observation_source()? != expected
            || !parent.jobs.check_live_claim_snapshot(&parent.token, |current| {
                current == &row && !*parent.control.cancellation().borrow()
            }).unwrap_or(false)
        { return Err(CHANGED.into()); }
        Ok(Some(checks))
    }
}

impl VerificationRunner for Verifier<'_> {
    fn optional_policy_checkpoint(&self){
        #[cfg(all(target_os="linux",feature="native-command-evidence"))]
        {
            if self.pump.busy_or_stopped(){return;}
            let Some(mount)=self.gate.job_policy_review.as_ref() else{return;};
            // Ticket polling itself is nonblocking. Nothing starts if the
            // typed downstream consumer has no slot. No waiting or retries
            // after consuming an approval.
            let Some((trigger,mut approved))=self.gate.job_policy_cycle.lock().ok()
                .and_then(|mut cycle|cycle.take_approved()) else{return;};
            let Some(delivery)=mount.reserve_command_delivery() else{
                if let Ok(mut cycle)=self.gate.job_policy_cycle.lock(){
                    cycle.finish_run(trigger,job_policy_cycle::Outcome::ConsumerUnavailable);
                }
                return;
            };
            let gate=Arc::clone(&self.gate);
            if !self.pump.start(|run|mount.spawn_command_task(run),move|lifetime|{
                use job_policy_cycle::Outcome;
                let outcome=(||{
                    let stopped=lifetime.abort_probe();
                    let max_millis=approved.max_millis();
                    let encoding=match gate.encode_job_owned_command(&mut approved,max_millis,stopped.clone()){
                        Ok(encoding)=>encoding,
                        Err(crate::native_advisory::job_owned_command::CommandPolicyError::Policy(refusal))
                            =>return Outcome::PolicyRefused(refusal),
                        Err(crate::native_advisory::job_owned_command::CommandPolicyError::Model(_))
                            =>return Outcome::ModelFailed,
                    };
                    let selected=encoding.readback().review().source.clone();
                    if !gate.command_signal_current(&selected){return Outcome::SourceChanged;}
                    let Some(parent)=gate.goals.parent.as_ref() else{return Outcome::SourceChanged;};
                    let cancellation=parent.control.cancellation();
                    let Some(mount)=gate.job_policy_review.as_ref() else{return Outcome::SourceChanged;};
                    let mount_abort=mount.abort_probe();
                    // The inbox retains a weak reference to this exact
                    // attempt only. It cannot keep the claim or mount alive.
                    let weak=Arc::downgrade(&gate);
                    let envelope=crate::job_worker::job_policy_owner::CommandPolicyDelivery::new(
                        encoding.into_signal(),move|| !stopped() && weak.upgrade()
                            .is_some_and(|gate|gate.command_signal_current(&selected)));
                    if lifetime.publish_if_live(|| !*cancellation.borrow() && cancellation.has_changed().is_ok()
                        && !mount_abort(),||{let _=delivery.send(envelope);}){Outcome::Queued}
                    else{Outcome::Stopped}
                })();
                tracing::debug!(event=%trigger.event,round=trigger.round,?outcome,"optional command advisory attempt");
                if let Ok(mut cycle)=gate.job_policy_cycle.lock(){cycle.finish_run(trigger,outcome);}
            }){
                if let Ok(mut cycle)=self.gate.job_policy_cycle.lock(){
                    cycle.finish_run(trigger,job_policy_cycle::Outcome::Stopped);
                }
            }
        }
    }

    fn verify<'a>(&'a self, steps: &'a [VerificationStep]) -> BoxFuture<'a, VerificationReport> {
        self.verify_obligations(steps, None, 0)
    }

    fn current_checks<'a>(&'a self, goal: &Goal, plan: &Plan)
        -> BoxFuture<'a, Result<Option<Vec<HistoricalCheck>>, String>>
    {
        let gate = Arc::clone(&self.gate);
        let (goal, plan) = (goal.clone(), plan.clone());
        Box::pin(async move {
            tokio::task::spawn_blocking(move || gate.current_checks(&goal, &plan))
                .await.map_err(|_| CHANGED.to_owned())?
        })
    }

    fn verify_obligations<'a>(&'a self, steps: &'a [VerificationStep],
        task: Option<&'a TaskId>, round: u32) -> BoxFuture<'a, VerificationReport>
    {
        Box::pin(async move {
            let refused = || VerificationReport {
                verdict: VerifyVerdict::Unverifiable,
                failing: vec![], unverifiable: vec![CHANGED.into()],
                evidence: vec![], failed_steps: 0,
            };
            let gate = Arc::clone(&self.gate);
            let Ok(Ok(before)) = tokio::task::spawn_blocking(move || gate.observation_source()).await
                else { return refused() };
            let gate = Arc::clone(&self.gate);
            let input = Arc::new((before, steps.to_vec(), task.cloned()));
            let observer: Box<CommandObserver> = Box::new(move |step| {
                let gate = Arc::clone(&gate);
                let input = Arc::clone(&input);
                Box::pin(async move {
                    matches!(tokio::task::spawn_blocking(move ||
                        gate.persist_observation(&input.0, &input.1, &step, input.2.as_ref(), round)
                    ).await, Ok(Ok(())))
                })
            });
            let report = self.inner.verify_observed(steps, Some(observer.as_ref())).await;
            if self.gate.validate().await.is_err() { return refused(); }
            report
        })
    }
}


#[cfg(all(test,target_os = "linux"))]
mod tests{
    use super::*;
    use harw_authority::{Permission,PermissionRequest};
    use harw_job_runtime::JobScope;
    use harw_runtime::EntryKind;
    use harw_types::{ApprovalActor,WorkspaceId};
    #[test]
    fn review_workspace_is_exact_origin_and_read_only()->Result<(),Box<dyn std::error::Error>>{
        let dir=tempfile::tempdir()?;
        let other=tempfile::tempdir()?;
        let ceiling=harw_runtime::root_sandbox(EntryKind::JobPlanNode,dir.path())?;
        let foreign_ceiling=harw_runtime::root_sandbox(EntryKind::JobPlanNode,other.path())?;
        let actor=ApprovalActor::Operator{id:"fixture".into()};
        let mut supported=0;
        for entry in [EntryKind::Tui,EntryKind::OneShot,EntryKind::McpServe,EntryKind::SessionHost]{
            let original=harw_runtime::root_sandbox(entry,dir.path())?;
            let scope=JobScope::new(original.workspace().tenant().clone(),original.workspace().workspace().clone(),actor.clone());
            let narrowed=review_workspace(&scope,dir.path(),&ceiling);
            if original.permissions().contains(Permission::ReadWorkspace){
                supported+=1;
                let read=narrowed.ok_or("matching origin")?;
                assert_eq!(read.workspace(),original.workspace());
                assert_eq!(read.permissions().iter().collect::<Vec<_>>(),vec![Permission::ReadWorkspace]);
                assert!(read.network_scope().is_empty());
                read.ensure_child_of(&original)?;
                assert!(review_workspace(&scope,dir.path(),&foreign_ceiling).is_none());
                let no_read=ceiling.restrict(&PermissionRequest::from_permissions([]));
                assert!(review_workspace(&scope,dir.path(),&no_read).is_none());
                let wrong=JobScope::new(scope.tenant().clone(),WorkspaceId::from_str("other"),actor.clone());
                assert!(review_workspace(&wrong,dir.path(),&ceiling).is_none());
            }else{assert!(narrowed.is_none());}
        }
        assert!(supported>0);
        let job_alias=JobScope::new(ceiling.workspace().tenant().clone(),ceiling.workspace().workspace().clone(),actor);
        assert!(review_workspace(&job_alias,dir.path(),&ceiling).is_none());
        Ok(())
    }
}
