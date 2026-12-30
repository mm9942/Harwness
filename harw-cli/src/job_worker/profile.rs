//! Shared execution capacity for the profile. A local task permit is only
//! backpressure for the poller. Every lease passes this same transaction.

use std::{
    io,
    time::{Duration, Instant},
};

use harw_job_runtime::{
    LaneStatus, StoredJob,
    lanes::{
        LANE_MEMORY, LANE_WORK_DRIVER,
        profile::{ProfileAdmission, ProfilePermit, read_limits_checked, refresh_profile},
    },
};
use harw_ops::memory_job::JobMemoryError;
use harw_session_store::{SessionStoreError, job_store::{IssuedWorkerClaim, PreparedWorkerStart}};

use super::*;
use crate::runtime_jobs::open_job_memory;

impl JobWorkerOptions {
    /// Detached jobs do not inherit lane policy from their workspace,
    /// project configuration or model. Use the same profile layers as serve.
    /// The ledger of an isolated project below the profile gets the same
    /// options, including the operator's limits from the profile ledger.
    pub(crate) fn for_profile(home: &Path, jobs: &JobStore) -> Result<Self, String> {
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))
            .map_err(|_| "Invalid active job profile.")?;
        let own = jobs.root() == profile.join("jobs");
        if !own && !is_ledger_of_a_part(&profile, jobs.root()) {
            return Err("The job belongs to another profile.".into());
        }
        // config_layers() also includes the current trusted repository.
        // Capacity belongs to the entire profile across all repositories.
        let config = harw_config::discover_config(&[home.to_path_buf(), profile.clone()])
            .map_err(|_| "Profile job configuration is invalid.")?;
        config
            .validate()
            .map_err(|_| "Profile job configuration is invalid.")?;
        let mut options = Self::from_config(&config);
        if !own {
            // Admission reads overrides beside the ledger, and `/lanes`
            // writes them only to the profile.
            let limits = read_limits_checked(&profile.join("jobs"))
                .map_err(|_| "Profile job lane limits are invalid.")?;
            if let Some(limit) = limits.get(LANE_WORK_DRIVER) {
                options.max_work_driver_runs = *limit;
            }
            if let Some(limit) = limits.get(LANE_MEMORY) {
                options.max_memory_runs = *limit;
            }
        }
        Ok(options)
    }

    pub(crate) fn for_serve(
        home: Option<&Path>,
        store: &JobStore,
        config: &harw_config::ResolvedConfig,
    ) -> Result<Self, String> {
        harw_job_runtime::lanes::profile::read_limits_checked(store.root())
            .map_err(|error| error.to_string())?;
        if let Some(home) = home
            && store
                .root()
                .parent()
                .and_then(Path::parent)
                .is_some_and(|p| p == home.join("profiles"))
        {
            return Self::for_profile(home, store);
        }
        // Explicit --config-dir uses its own store and config root.
        Ok(Self::from_config(config))
    }

    /// Enter the profile's existing WorkDriver lane. The private handle
    /// supplies only the job row. Limits, locks and expiry for ordinary
    /// jobs continue to come from the active profile.
    #[cfg(all(target_os = "linux", feature = "onion"))]
    pub(crate) fn reserve_paired(
        home: &Path,
        profile: &str,
        private: &harw_job_store::FsJobRecordStore,
        job: &StoredJob,
        holder: &str,
    ) -> io::Result<Option<ProfileAdmission>> {
        if harw_home::active_profile_name(home) != profile {
            return Err(io::Error::other("Paired job profile changed."));
        }
        let dir = harw_home::profile_dir(home, profile).map_err(io::Error::other)?;
        let jobs = JobStore::new(&dir);
        let limits = Self::for_profile(home, &jobs).map_err(io::Error::other)?.limits();
        ProfileAdmission::reserve_paired(
            jobs.root(), limits, private.records(), job, holder, |row| expire(&jobs, row),
        )
    }

    fn limits(self) -> [usize; 2] {
        [self.lane_limit(), self.memory_limit()]
    }
}

// Whether `root` is exactly `<profile>/project-parts/<part>/jobs`. Whether the
// part may be used is decided by `ledger_memory`.
fn is_ledger_of_a_part(profile: &Path, root: &Path) -> bool {
    let parts = project_parts_dir(profile);
    root.parent().is_some_and(|part| {
        root == part.join("jobs")
            && part.parent() == Some(parts.as_path())
            && part
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| harw_session_store::PartId::parse(name).is_ok())
    })
}

fn scope_in_root(row: &StoredJob, cwd: &Path) -> bool {
    let harw_types::ApprovalActor::Operator { id } = row.scope.submitter() else {
        return false;
    };
    if !is_scope_identifier(id)
        || row
            .input
            .get("requested_by")
            .is_some_and(|owner| owner.as_str() != Some(id.as_str()))
        || check_input_declared_scope(&row.scope, &row.input).is_err()
    {
        return false;
    }
    // The operator may have submitted from any supported local entry.
    // Reconstruct its trusted workspace binding, not the job sandbox alias.
    use harw_runtime::EntryKind;
    [
        EntryKind::Tui,
        EntryKind::OneShot,
        EntryKind::McpServe,
        EntryKind::SessionHost,
    ]
    .into_iter()
    .any(|entry| {
        harw_runtime::root_sandbox(entry, cwd).is_ok_and(|sandbox| {
            row.scope.tenant() == sandbox.workspace().tenant()
                && row.scope.workspace() == sandbox.workspace().workspace()
        })
    })
}

fn approved_cycle(jobs: &JobStore, row: &StoredJob, cwd: Option<&Path>) -> bool {
    let Some(cwd) = cwd.and_then(|path| path.canonicalize().ok()) else {
        return false;
    };
    if !scope_in_root(row, &cwd) || !jobs.is_ordinary_profile_job(row).unwrap_or(false) {
        return false;
    }
    let Ok(input) = harw_plan_bridge::cycle_job::IntentCycleJobInput::from_job(row) else {
        // Preserve a failure receipt for malformed local direct jobs only.
        // Never reinterpret a claimed binding that failed to decode.
        return row.input.get("workspace_root").is_none() && row.input.get("tenant").is_none();
    };
    input.workspace_root.as_deref() == Some(cwd.as_path())
}

// The memory of a cycle, and of a run with released sources, checks the owner
// of the part again and does not know every assistant. A claim would only fail
// the job, so it stays `Ready`.
fn job_finds_its_part(jobs: &JobStore, root: Option<&JobRuntimeRoot>, stored: &StoredJob) -> bool {
    !is_part_ledger(jobs)
        || root.is_some_and(|root| {
            !matches!(
                open_job_memory(&root.home, &root.cwd, jobs, stored),
                Err(JobMemoryError::WrongLedger)
            )
        })
}

/// Whether this worker may claim the row. Work with released sources follows
/// the rule of the work it contains; a malformed envelope is never claimed.
pub(super) fn may_serve(
    jobs: &JobStore,
    root: Option<&JobRuntimeRoot>,
    stored: &StoredJob,
) -> bool {
    let cwd = root.map(|root| root.cwd.as_path());
    let Ok((effective, released)) = effective_job(stored) else {
        return false;
    };
    let row = effective.as_ref();
    if intent_cycle_job::is_intent_cycle_kind(&row.job.kind) {
        return approved_cycle(jobs, row, cwd) && job_finds_its_part(jobs, root, stored);
    }
    if !work_driver_job::is_work_driver_kind(&row.job.kind) {
        return true;
    }
    if crate::chat_work_driver::require_start_budget(row).is_err()
        || !crate::chat_work_driver::serve_can_claim(jobs, cwd, &row.job.id)
        || (released.is_some() && !job_finds_its_part(jobs, root, stored))
    {
        return false;
    }
    match jobs.work_driver_launch_digest(&row.job.id) {
        Ok(Some(_)) => cwd
            .and_then(|path| path.canonicalize().ok())
            .is_some_and(|path| {
                crate::chat_work_driver::check_local_record(row, &path, None).is_ok()
            }),
        // Established direct jobs have no detached launch sidecars.
        Ok(None) => cwd.is_some_and(|path| scope_in_root(row, path)),
        Err(_) => false,
    }
}

fn expire(jobs: &JobStore, row: &StoredJob) -> io::Result<bool> {
    if !row
        .lease
        .as_ref()
        .is_some_and(|lease| matches!(lease.holder.as_str(), WORKER_ID | PERSONAL_CYCLE_WORKER_ID))
    {
        return Ok(false);
    }
    jobs.reconcile_expired_exact(row).map_err(io::Error::other)
}

pub(super) async fn refresh(
    jobs: Arc<JobStore>,
    defaults: JobWorkerOptions,
) -> Result<Option<Vec<LaneStatus>>, String> {
    tokio::task::spawn_blocking(move || {
        refresh_profile(jobs.root(), defaults.limits(), |row| expire(&jobs, row))
    })
    .await
    .map_err(|_| "Profile capacity worker stopped.")?
    .map_err(|error| error.to_string())
}

/// Admission for the one-use Personal UIA cycle entry. This function owns
/// no launch, membership, job or grant lock while waiting for capacity.
#[cfg(all(target_os = "linux", feature = "onion"))]
pub(crate) fn personal_admission(
    home: &Path,
    jobs: &JobStore,
    row: &StoredJob,
    mut current: impl FnMut() -> Result<(), String>,
) -> Result<ProfileAdmission, String> {
    if is_part_ledger(jobs) {
        return Err("Personal UIA jobs do not run in an isolated project.".into());
    }
    let defaults = JobWorkerOptions::for_profile(home, jobs)?;
    if !harw_plan_bridge::cycle_job::needs_personal_launcher(row) {
        return Err("The exact Personal UIA job is required.".into());
    }
    wait_for_capacity(jobs, row, defaults, PERSONAL_CYCLE_WORKER_ID, true, || {
        current()
    })?
    .ok_or_else(|| "No profile capacity for this Personal UIA job.".into())
}

fn wait_for_capacity(
    jobs: &JobStore,
    row: &StoredJob,
    defaults: JobWorkerOptions,
    worker: &str,
    wait: bool,
    mut current: impl FnMut() -> Result<(), String>,
) -> Result<Option<ProfileAdmission>, String> {
    let start = Instant::now();
    let remaining = crate::chat_work_driver::remaining_wall(row);
    loop {
        if wait
            && (start.elapsed() >= remaining
                || crate::chat_work_driver::remaining_wall(row).is_zero())
        {
            return Err("The approved job budget elapsed before the claim.".into());
        }
        current()?;
        match ProfileAdmission::reserve(jobs.root(), defaults.limits(), row, worker, |prior| {
            expire(jobs, prior)
        }) {
            Ok(Some(guard)) => return Ok(Some(guard)),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.to_string()),
        }
        if !wait {
            return Ok(None);
        }
        if jobs.get(&row.job.id).map_err(|error| error.to_string())? != *row {
            return Err("Job changed while awaiting profile capacity.".into());
        }
        std::thread::sleep(
            Duration::from_millis(200).min(remaining.saturating_sub(start.elapsed())),
        );
    }
}

/// In-process custody of the actual issued claim AND the physical profile
/// reservation. Neither proof may be recreated from a row or a worker name.
/// This does not grant model authority or remove the runner's live fence.
struct ActiveProfileClaim {
    issued: IssuedWorkerClaim,
    permit: ProfilePermit,
}

impl ActiveProfileClaim {
    fn activate(
        store: &JobStore,
        seat: ProfileAdmission,
        issued: IssuedWorkerClaim,
    ) -> Result<Self, String> {
        let claim = issued.claim_for(store).ok_or("Original claim store unavailable.")?;
        let permit = seat.activate(claim).map_err(|error| error.to_string())?;
        if !permit.matches_activated_claim(claim) {
            return Err("The activated profile reservation did not match the issued claim.".into());
        }
        Ok(Self { issued, permit })
    }

    fn claim_for(&self, store: &JobStore) -> Option<&JobClaim> {
        self.issued
            .claim_for(store)
            .filter(|claim| self.permit.matches_activated_claim(claim))
    }

    fn matches_renewed(&self,store:&JobStore,claim:&JobClaim)->bool{
        self.claim_for(store).is_some_and(|original|
            original.token==claim.token && original.scope==claim.scope
            && original.job.id==claim.job.id && original.job.kind==claim.job.kind
            && original.job.attempts==claim.job.attempts
            && claim.job.state==JobState::Running && !claim.lease.is_expired(Timestamp::now())
            && self.permit.matches_activated_claim(claim))
    }

    fn prepare_start(&self, store: &JobStore) -> Option<PreparedWorkerStart> {
        self.claim_for(store)?;
        self.issued.prepare_worker_start(store)
    }
}

/// The runner is the sole long-lived owner. Dropping its custody retires
/// the issuer even if a scoped synchronous visitor is still unwinding.
/// The physical locks may only be retained conservatively until such a
/// visitor returns; no new observation may start after retirement.
struct RunnerProfileCustody {
    active:Arc<ActiveProfileClaim>,
}
impl RunnerProfileCustody{
    fn new(active:ActiveProfileClaim)->Self{Self{active:Arc::new(active)}}
    fn candidate(&self)->ProfileReviewWitness{
        ProfileReviewWitness{owner:Arc::downgrade(&self.active)}
    }
}
impl Drop for RunnerProfileCustody{
    fn drop(&mut self){self.active.issued.retire_worker_source();}
}

/// Weak, non-cloneable custody handed only to the ordinary direct worker.
/// A scoped visitor can borrow the original issuer, never take ownership,
/// serialize it, replace it, or extend the runner's logical lifetime.
pub(super) struct ProfileReviewWitness {
    owner:std::sync::Weak<ActiveProfileClaim>,
}
impl ProfileReviewWitness{
    pub(super) fn matches_renewed(&self,store:&JobStore,claim:&JobClaim)->bool{
        self.owner.upgrade().is_some_and(|active|active.matches_renewed(store,claim))
    }
    fn matches_owner(active:&ActiveProfileClaim,store:&JobStore,token:&harw_job_runtime::LeaseToken,
        scope:&harw_job_runtime::JobScope)->bool{
        active.claim_for(store).is_some_and(|original|
            &original.token==token && &original.scope==scope
            && matches!(&original.job.kind,JobKind::Custom(name) if name=="work_driver"))
    }
    pub(super) fn live_for(&self,store:&JobStore,token:&harw_job_runtime::LeaseToken,
        scope:&harw_job_runtime::JobScope)->bool{
        self.owner.upgrade().is_some_and(|active|Self::matches_owner(&active,store,token,scope))
    }
    pub(super) fn matches_issued(&self,store:&JobStore,token:&harw_job_runtime::LeaseToken,
        scope:&harw_job_runtime::JobScope,issued:&IssuedWorkerClaim)->bool{
        self.owner.upgrade().is_some_and(|active|Self::matches_owner(&active,store,token,scope)
            && std::ptr::eq(&active.issued,issued))
    }
    /// Synchronous, scoped source use only. The result cannot borrow the
    /// issuer or the live predicate; no strong owner is returned. The
    /// visitor must use the live predicate at all authorization boundaries.
    pub(super) fn visit<T>(&self,store:&JobStore,token:&harw_job_runtime::LeaseToken,
        scope:&harw_job_runtime::JobScope,
        read:impl for<'a> FnOnce(&'a IssuedWorkerClaim,&'a dyn Fn()->bool)->T)->Option<T>{
        let active=self.owner.upgrade()?;
        let live=||Self::matches_owner(&active,store,token,scope);
        if !live(){return None;}
        let result=read(&active.issued,&live);
        live().then_some(result)
    }
}

/// A candidate is only an internal custody handoff, not a policy or source
/// approval. Actual descriptor-relative route and live row checks remain
/// mandatory when resolving a policy and reading source.
#[cfg(unix)]
fn ordinary_review_candidate(store:&JobStore,root:Option<&JobRuntimeRoot>,
    record:&StoredJob,detached:bool,route:WorkDriverModelRoute)->bool{
    if detached || route!=WorkDriverModelRoute::Configured || is_part_ledger(store)
        || !matches!(&record.job.kind,JobKind::Custom(name) if name=="work_driver")
        || harw_ops::work_driver::has_admitted_launch(record)
    {return false;}
    let Some(root)=root else{return false;};
    let Ok(profile)=harw_home::profile_dir(&root.home,&harw_home::active_profile_name(&root.home))
        else{return false;};
    if store.root()!=profile.join("jobs") || !scope_in_root(record,&root.cwd)
        || store.is_ordinary_profile_job(record).ok()!=Some(true)
        || store.work_driver_launch_digest(&record.job.id).ok()!=Some(None)
        || !matches!(store.get_approval(&record.job.id),Ok(None))
    {return false;}
    let Ok(input)=harw_ops::work_driver::WorkDriverJobInput::from_job(record) else{return false;};
    input.schema_version==harw_ops::work_driver::WORK_DRIVER_INPUT_SCHEMA_VERSION
        && input.tenant.as_ref()==Some(record.scope.tenant()) && input.prerequisites.is_none()
        && !input.goal_id.is_empty() && input.plan_id.as_ref().is_some_and(|id|!id.is_empty())
        && input.plan_revision.is_some_and(|rev|rev>0) && input.admitted_plan.is_some()
        && !["personal_execution","admitted_launch_digest","work_kind","project_observation_origin"]
            .iter().any(|key|record.input.get(*key).is_some())
        && matches!(record.scope.submitter(),harw_types::ApprovalActor::Operator{id}
            if id==&input.requested_by)
}

impl WorkerServices {
    pub(super) async fn run_ready_lane(
        &self,
        record: StoredJob,
        detached: Option<crate::chat_work_driver::DetachedLaunch>,
        defaults: JobWorkerOptions,
    ) -> Result<bool, String> {
        let driver_model_route=self.driver_model_route;
        let store = Arc::clone(&self.store);
        let context = Arc::clone(&self.context);
        let ttl = SignedDuration::from_secs(LEASE_TTL_SECONDS);
        // Tokio cannot abort a blocking task that already started. Dropping
        // the lane future instead withdraws authority to publish its claim.
        let (admitting, live) = tokio::sync::oneshot::channel::<()>();
        let claimed = tokio::task::spawn_blocking(move || {
            let current = || -> Result<(), String> {
                if admitting.is_closed() {
                    return Err("The job worker stopped during admission.".into());
                }
                if let Some(launch) = detached.as_ref() {
                    let root = context
                        .runtime_root
                        .as_ref()
                        .ok_or("WorkDriver workspace unavailable")?;
                    launch.check(&store, &root.cwd, &record)?;
                } else if !may_serve(&store, context.runtime_root.as_ref(), &record) {
                    return Err("This job is outside the profile worker's launch scope.".into());
                }
                Ok(())
            };
            let seat = match wait_for_capacity(
                &store,
                &record,
                defaults,
                WORKER_ID,
                detached.is_some(),
                current,
            ) {
                Ok(Some(seat)) => seat,
                Ok(None) => return Ok::<_, String>(None),
                Err(_)
                    if detached.is_some()
                        && store
                            .get(&record.job.id)
                            .is_ok_and(|row| row.job.state != JobState::Ready) =>
                {
                    // A concurrent daemon claimed or cancelled the exact job.
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            current()?;
            // This optional preflight performs control-plane reads only on
            // the blocking admission thread. Final policy checks remain
            // mandatory on the exact live issued source.
            #[cfg(unix)]
            let review_candidate=ordinary_review_candidate(&store,context.runtime_root.as_ref(),
                &record,detached.is_some(),driver_model_route);
            #[cfg(not(unix))]
            let review_candidate={let _=driver_model_route;false};
            let request = ClaimRequest {
                worker_id: WORKER_ID.to_owned(),
                lease_ttl: ttl,
                now: Timestamp::now(),
            };
            let acquired = store.claim_worker_exact_issued(&record, &request, || {
                current().is_ok() && !admitting.is_closed()
            });
            let issued = match acquired {
                Ok(issued) => issued,
                Err(
                    SessionStoreError::JobClaimChanged { .. }
                    | SessionStoreError::JobLockContended { .. },
                ) => return Ok(None),
                Err(error) => return Err(error.to_string()),
            };
            let active = ActiveProfileClaim::activate(&store, seat, issued)?;
            Ok(Some((record.input, active, review_candidate)))
        })
        .await
        .map_err(|_| "Profile lane admission task failed.")??;
        drop(live);
        let Some((input, active, review_candidate)) = claimed else {
            return Ok(false);
        };
        let custody=RunnerProfileCustody::new(active);
        let prepared = custody.active
            .prepare_start(&self.store)
            .ok_or("Original active profile claim unavailable.")?;
        let runner = DurableJobRunner::new(Arc::clone(&self.store), Arc::clone(&self.executions));
        let services = self.clone();
        let candidate=review_candidate.then(||custody.candidate());
        let completed = runner
            .run_prepared_worker_start(prepared, ttl, move |claim, _| {
                let proof=candidate.filter(|proof|proof.matches_renewed(&services.store,&claim));
                services.execution_with_profile_review(claim,input,None,proof)
            })
            .await;
        // Hold both proofs through the runner's durable completion/error,
        // not just through its execution callback. No model is installed.
        drop(custody);
        completed.map_err(|error| error.to_string())?;
        Ok(true)
    }
}

#[cfg(test)]
mod custody_tests {
    use super::*;
    use harw_job_runtime::{Job, JobScope, RetryPolicy};
    use harw_types::{ApprovalActor, TenantId, WorkspaceId};

    #[test]
    fn actual_profile_custody_requires_issued_claim_and_exact_store()
        -> Result<(), Box<dyn std::error::Error>> {
        custody_fixture(false)
    }

    #[test]
    fn review_witness_cannot_survive_runner_custody()
        ->Result<(),Box<dyn std::error::Error>>{
        fn assert_send_sync<T:Send+Sync>(){}
        assert_send_sync::<ActiveProfileClaim>();
        assert_send_sync::<ProfileReviewWitness>();
        custody_fixture(true)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_profile_dispatch_supplies_revocable_review_witness()
        ->Result<(),Box<dyn std::error::Error>>{
        use harw_ops::work_driver::{WorkDriverJobInput,AdmittedPlanBaseline,WORK_DRIVER_INPUT_SCHEMA_VERSION};
        use harw_plan::{FilePlanStore,PlanStore,PlanId};
        let temp=tempfile::tempdir()?;
        let home=temp.path().join("home");
        let cwd=temp.path().join("workspace");
        std::fs::create_dir_all(&home)?;
        std::fs::create_dir_all(&cwd)?;
        let profile=harw_home::profile_dir(&home,&harw_home::active_profile_name(&home))?;
        std::fs::create_dir_all(&profile)?;
        let store=Arc::new(JobStore::new(&profile));
        let sandbox=harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui,&cwd)?;
        let tenant=sandbox.workspace().tenant().clone();
        let scope=JobScope::new(tenant.clone(),sandbox.workspace().workspace().clone(),
            ApprovalActor::Operator{id:"local".into()});
        let plans=FilePlanStore::new(&temp.path().join("fixture-plans"))?;
        let plan_id=PlanId::new("one");
        plans.create_for_tenant(plan_id.clone(),"synthetic".into(),Some(tenant.clone()),"human:fixture")?;
        let plan=plans.current()?;
        let input=WorkDriverJobInput{
            schema_version:WORK_DRIVER_INPUT_SCHEMA_VERSION,goal_id:"one".into(),
            plan_id:Some(plan_id.as_str().into()),plan_revision:Some(plan.revision.value()),
            admitted_plan:Some(AdmittedPlanBaseline::capture(&plan)?),prerequisites:None,
            orchestrator_role:"driver".into(),requested_by:"local".into(),
            spec:harw_agent_dsl::ir_v2::WorkDriverSpec{
                max_iterations:2,max_parallel_workers:1,max_attempts_per_worker:1,stall_iterations:1,
                worker_role:"analyst".into(),judge_role:None,verify:vec![],token_budget:Some(1000),wall_budget_secs:None,
            },frozen_scope:None,tenant:Some(tenant),
        };
        let now=Timestamp::now();
        let mut job=Job::new(WorkId::new(),JobKind::Custom("work_driver".into()),Budget::unbounded(),
            RetryPolicy{max_attempts:1,base_delay:SignedDuration::from_secs(1),factor:1.0,
                max_delay:SignedDuration::from_secs(1),jitter:0.0},now);
        job.mark_ready(now)?;
        let row=StoredJob{job,scope,input:serde_json::to_value(input)?,submitted_at:now,not_before:now,
            lease:None,lease_epoch:0,completion:None,cancellation:None,revision:0,trace:None};
        store.admit(&row)?;
        let root=JobRuntimeRoot{home,cwd};
        assert!(ordinary_review_candidate(&store,Some(&root),&row,false,WorkDriverModelRoute::Configured));
        assert!(!ordinary_review_candidate(&store,Some(&root),&row,true,WorkDriverModelRoute::Configured));
        assert!(!ordinary_review_candidate(&store,Some(&root),&row,false,WorkDriverModelRoute::PersonalCatalog));
        assert!(!ordinary_review_candidate(&store,None,&row,false,WorkDriverModelRoute::Configured));
        #[cfg(target_os = "linux")]
        let (policy_host, policy_mount, _policy_stop) = {
            let host = crate::job_worker::job_policy_owner::fixture_idle_host(&temp.path().join("policy-host"))?;
            let bootstrap = crate::job_worker::job_policy_owner::JobPolicyReviewBootstrap::new(
                &host,harw_runtime::EntryKind::Tui,1,|_|Ok(()));
            let mount=crate::job_worker::job_policy_owner::bind(store.clone(),&root.home,&root.cwd,bootstrap)?;
            let (stop,shutdown)=tokio::sync::watch::channel(false);
            assert!(mount.start(&store,shutdown));
            (host,mount,stop)
        };
        let context=Arc::new(JobWorkerContext{transcript_root:temp.path().join("transcripts"),
            configured_submitters:Arc::new(BTreeSet::from(["local".to_owned()])),runtime_root:Some(root),
            knowledge:None,verify_runner:None});
        let mut services=WorkerServices::new(store.clone(),Arc::new(JobExecutionRegistry::new()),
            Arc::new(harw_core::EchoModelProvider::new("unused")),None,context);
        #[cfg(target_os = "linux")]
        {services.job_policy_review=Some(policy_mount.clone());}
        let received=Arc::new(Mutex::new(None));
        let out=received.clone();
        services.executor=Arc::new(move |task:ClaimTask|->ClaimFuture {
            let out=out.clone();
            Box::pin(async move{
                let Some(proof)=task.profile_review else{
                    task.control.signal_completion();
                    return JobOutcome::Failed{reason:"missing physical review witness".into()};
                };
                let token=task.claim.token.clone();let scope=task.claim.scope.clone();
                assert!(proof.matches_renewed(&task.job_store,&task.claim));
                assert_eq!(proof.visit(&task.job_store,&token,&scope,|issuer,live|
                    live() && issuer.claim_for(&task.job_store).is_some()),Some(true));
                #[cfg(target_os = "linux")]
                {
                    let mount=task.job_policy_review.as_ref().expect("missing policy mount witness");
                    assert_eq!(proof.visit(&task.job_store,&token,&scope,|issuer,live|{
                        mount.visit(&task.job_store,issuer,live,|_,mount_live|mount_live())
                    }),Some(Some(true)));
                    let reopened=Arc::new(JobStore::new(task.job_store.root().parent().expect("profile")));
                    assert_eq!(proof.visit(&task.job_store,&token,&scope,|issuer,live|{
                        mount.visit::<()>(&reopened,issuer,live,|_,_|panic!("reopened store"))
                    }),Some(None));
                }
                if let Ok(mut slot)=out.lock(){*slot=Some((proof,token,scope));}
                task.control.signal_completion();
                JobOutcome::Succeeded{result:serde_json::json!({"fixture":true})}
            })
        });
        let work=row.job.id.clone();
        assert!(services.run_ready_lane(row,None,JobWorkerOptions::default()).await?);
        assert_eq!(store.get(&work)?.job.state,JobState::Completed);
        let (proof,token,scope)=received.lock().map_err(|_|io::Error::other("fixture lock"))?
            .take().ok_or_else(||io::Error::other("missing dispatch witness"))?;
        assert!(!proof.live_for(&store,&token,&scope));
        assert!(proof.visit(&store,&token,&scope,|_,_|panic!("retired dispatch")).is_none());
        #[cfg(target_os = "linux")]
        {
            assert!(!policy_host.is_draining());
            drop(policy_mount);
        }
        Ok(())
    }

    fn custody_fixture(review:bool)->Result<(),Box<dyn std::error::Error>>{
        let home = tempfile::tempdir()?;
        let original = Arc::new(JobStore::new(home.path()));
        let reopened = Arc::new(JobStore::new(home.path()));
        let now = Timestamp::now();
        let mut job = Job::new(
            WorkId::from_str("profile-custody"),
            JobKind::Custom("work_driver".into()),
            Budget::unbounded(),
            RetryPolicy {
                max_attempts: 1,
                base_delay: SignedDuration::from_secs(1),
                factor: 1.0,
                max_delay: SignedDuration::from_secs(1),
                jitter: 0.0,
            },
            now,
        );
        job.mark_ready(now)?;
        let row = StoredJob {
            job,
            scope: JobScope::new(
                TenantId::from_str("tenant"),
                WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator { id: "local".into() },
            ),
            input: serde_json::json!({"fixture":true}),
            submitted_at: now,
            not_before: now,
            lease: None,
            lease_epoch: 0,
            completion: None,
            cancellation: None,
            revision: 0,
            trace: None,
        };
        original.admit(&row)?;
        let seat = ProfileAdmission::reserve(original.root(), [1, 1], &row, WORKER_ID, |_| Ok(false))?
            .ok_or_else(|| io::Error::other("missing profile reservation"))?;
        let request = ClaimRequest {
            worker_id: WORKER_ID.to_owned(),
            lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        };
        let issued = original.claim_worker_exact_issued(&row, &request, || true)?;
        let active = ActiveProfileClaim::activate(&original, seat, issued)?;
        assert!(active.claim_for(&original).is_some());
        assert!(active.claim_for(&reopened).is_none());
        assert!(active.prepare_start(&reopened).is_none());
        let prepared = active.prepare_start(&original).ok_or_else(|| io::Error::other("missing prepared start"))?;
        assert!(active.prepare_start(&original).is_none());
        let (held, claim) = original.hold_prepared_worker_start(prepared, request.lease_ttl)?;
        held.still_live()?;
        assert_eq!(claim.job.id, row.job.id);
        drop(held);
        let current = original.get(&row.job.id)?;
        assert_eq!(current.revision, 2);
        assert!(!harw_job_runtime::lanes::profile::abandoned_charge(original.root(), &current)?);
        if review {
            let custody=RunnerProfileCustody::new(active);
            let witness=custody.candidate();
            let token=&claim.token;
            let scope=&claim.scope;
            assert!(witness.matches_renewed(&original,&claim));
            assert!(!witness.matches_renewed(&reopened,&claim));
            let mut wrong=claim.clone();wrong.token.nonce.push('x');
            assert!(!witness.matches_renewed(&original,&wrong));
            let mut wrong=claim.clone();
            wrong.scope=JobScope::new(TenantId::from_str("foreign"),WorkspaceId::from_str("workspace"),
                ApprovalActor::Operator{id:"local".into()});
            assert!(!witness.matches_renewed(&original,&wrong));
            assert_eq!(witness.visit(&original,token,scope,|issued,live|{
                assert!(live());
                assert!(witness.matches_issued(&original,token,scope,issued));
                issued.claim_for(&original).map(|origin|origin.token.clone())
            }),Some(Some(token.clone())));
            assert!(witness.visit(&reopened,token,scope,|_,_|panic!("foreign reader")).is_none());
            // Simulate a delayed synchronous visitor retaining the physical
            // allocation. Runner drop must revoke logically *now*, not when
            // the last visitor finally releases its Arc.
            let delayed=Arc::clone(&custody.active);
            drop(custody);
            assert!(!witness.live_for(&original,token,scope));
            assert!(!witness.matches_renewed(&original,&claim));
            assert!(delayed.issued.claim_for(&original).is_none());
            assert!(witness.visit(&original,token,scope,|_,_|panic!("retired reader")).is_none());
            assert!(!harw_job_runtime::lanes::profile::abandoned_charge(original.root(),&current)?);
            drop(delayed);
        }else{drop(active);}
        assert!(harw_job_runtime::lanes::profile::abandoned_charge(original.root(), &current)?);
        assert_eq!(original.get(&row.job.id)?.job.state, JobState::Running);
        Ok(())
    }
}
