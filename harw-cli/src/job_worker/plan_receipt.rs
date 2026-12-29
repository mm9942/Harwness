//! Durable artifact observation. The JobStore owns terminal publication;
//! only the bridge can project a committed observation into the plan.
use super::*;

/// A job worker and the interactive plan have distinct tenants. Resolve the
/// local owner afresh, then authorize just the admitted verification read.
/// Neither the ordinary job ceiling nor a caller-selected tenant is a grant.
pub(super) fn local_services(
    base: &Arc<PlanNodeServices>, jobs: &JobStore, context: &JobWorkerContext,
    scope: &harw_job_runtime::JobScope, payload: &PlanNodePayload,
) -> Result<Arc<PlanNodeServices>, String> {
    use crate::runtime_entry::{LocalMemory, local_principal, profile_sessions_root, runtime_spec};
    use harw_runtime::EntryKind;
    let root = context.runtime_root.as_ref().ok_or("missing local runtime")?;
    let project = base.sandbox().workspace().canonical_root();
    let pin = local_artifact_base(project, scope, &payload.plan_id, payload.task_id.as_str(),
        payload.plan_revision)?;
    if payload.contract.base_revision != pin || payload.read_scope.len() != 1
        || !payload.contract.allowed_paths.is_empty() || !payload.write_scope.is_empty()
        || !payload.forbidden_scope.is_empty()
        || !base.sandbox().permissions().contains(Permission::ReadWorkspace)
    {
        return Err("artifact scope or project binding changed".into());
    }
    let spec = runtime_spec(EntryKind::Analyze, &root.home, &root.cwd,
        local_principal(harw_types::IngressSurface::Cli));
    if spec.embedded.is_some() {
        return Err("embedded artifact admission unavailable".into());
    }
    let (config, agents, _) = harw_runtime::load_config_with_agents(&spec)
        .map_err(|_| "local configuration unavailable")?;
    let plan = crate::plan_tool_config_from_section(&config.harness.tools.plan)?;
    let memory = LocalMemory::resolve(&spec, &config, &agents, &profile_sessions_root(&root.home)?)?;
    let active = harw_home::profile_dir(&root.home, &harw_home::active_profile_name(&root.home))
        .map_err(|_| "local profile unavailable")?;
    let home = memory.context();
    if !plan.is_enabled() || !plan.persist || home.project.root != project
        || home.memory.state() != harw_home::ProjectMemoryState::Ordinary
        || harw_runtime::job_store_root(home).as_ref() != Some(&active)
        || !harw_runtime::ledger_matches(home, jobs)
    {
        return Err("artifact ledger, plan or profile changed".into());
    }
    memory.check_session(None)?;
    let local = harw_runtime::root_sandbox(EntryKind::Tui, project)
        .map_err(|_| "local workspace unavailable")?;
    let exact = harw_authority::FileWriteScope::exact_files(payload.read_scope.iter().cloned())
        .map_err(|_| "invalid artifact path")?;
    if !exact.is_subset_of(base.sandbox().write_scope()) || !exact.is_subset_of(local.write_scope()) {
        return Err("artifact exceeds the inherited path ceiling".into());
    }
    let narrowed = local.restrict(&PermissionRequest::from_permissions([Permission::ReadWorkspace])
        .with_write_scope(exact));
    Ok(Arc::new(PlanNodeServices::new(Arc::clone(&base.plan), narrowed, base.actor().to_owned())))
}


#[allow(clippy::too_many_arguments, reason = "exact plan, job, scope and cancellation bindings")]
pub(super) async fn verify(
    services: Arc<PlanNodeServices>, jobs: Arc<JobStore>, mut claim: JobClaim,
    payload: PlanNodePayload, input: serde_json::Value, revision: harw_plan::RevisionId,
    sandbox: SandboxSpec, control: Arc<WorkerExecutionControl>,
) -> JobOutcome {
    let started = std::time::Instant::now();
    if let Err(reason) = check_claim_fence(&claim) {
        return JobOutcome::Blocked { reason };
    }
    if let Err(reason) = settle_claim_usage(&jobs, &mut claim).await {
        return JobOutcome::Blocked { reason };
    }
    let result = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let cancelled = control.cancellation();
        let check = || -> Result<(), String> {
            if *cancelled.borrow() {
                return Err("artifact verification cancelled".into());
            }
            if local_artifact_base(sandbox.workspace().canonical_root(), &claim.scope,
                &payload.plan_id, payload.task_id.as_str(), payload.plan_revision)?
                != payload.contract.base_revision
            {
                return Err("artifact root changed before commit".into());
            }
            if verify_plan_dispatch(&services, &jobs, &claim, &payload, &input, revision)?
                != PlanNodeKind::Verification
            {
                return Err("artifact verification requires a verification node".into());
            }
            Ok(())
        };
        check()?;
        let mut usage = claim.job.usage.clone();
        let budget = &claim.job.budget;
        budget.charge_tool_call(&mut usage).map_err(|_| "artifact read budget exhausted")?;
        budget.check(&usage).map_err(|_| "artifact job budget exhausted")?;
        jobs.record_usage(&claim.job.id, &claim.token, &usage)
            .map_err(|_| "artifact read reservation rejected")?;
        let observation = PlanJobBridge::verify_artifact_claim(
            services.plan(), &jobs, &claim, &sandbox, &payload.task_id, revision, services.actor(),
        );
        let elapsed = SignedDuration::try_from(started.elapsed()).map_err(|_| "time overflow")?;
        budget.charge_wall(&mut usage, elapsed).map_err(|_| "artifact time budget exhausted")?;
        jobs.record_usage(&claim.job.id, &claim.token, &usage)
            .map_err(|_| "artifact accounting rejected")?;
        check()?;
        observation
    }).await;
    match result {
        Ok(Ok(result)) => JobOutcome::Succeeded { result },
        Ok(Err(reason)) => JobOutcome::Blocked { reason },
        Err(_) => JobOutcome::Blocked { reason: "artifact verifier interrupted".into() },
    }
}

/// Acknowledgement is the matching plan evidence and completion batch.
/// Pending jobs, revoked leases, failed jobs and already acknowledged nodes
/// are never inferred from a missing file or a separate checkpoint.
pub(super) async fn reconcile(
    services: &Arc<PlanNodeServices>, jobs: &Arc<JobStore>, only: Option<WorkId>,
    context: &Arc<JobWorkerContext>,
) {
    let context = Arc::clone(context);
    let services = Arc::clone(services);
    let jobs = Arc::clone(jobs);
    let pending = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let current = match services.plan().current() {
            Ok(plan) => plan,
            Err(harw_plan::PlanError::PlanNotFound) => return Ok(()),
            Err(_) => return Err("artifact recovery plan unavailable".into()),
        };
        let mut refused = false;
        for node in &current.nodes {
            if node.status != harw_plan::PlanNodeStatus::InProgress
                || node.kind != PlanNodeKind::Verification
                || !node.input_contracts.iter().any(|c| c.as_str().starts_with("harw.artifact.bytes.v1:"))
            {
                continue;
            }
            let Some(work) = PlanJobBridge::assigned_admission_id(node) else { continue };
            if only.as_ref().is_some_and(|id| id != &work) {
                continue;
            }
            let Ok(record) = jobs.get(&work) else {
                refused = true;
                continue;
            };
            if record.job.state == JobState::Completed {
                let local = PlanNodePayload::parse(&record.input).and_then(|payload|
                    local_services(&services, &jobs, &context, &record.scope, &payload));
                let Ok(bound) = local else {
                    refused = true;
                    continue;
                };
                if PlanJobBridge::publish_artifact_result(
                    bound.plan(), &jobs, bound.sandbox(), &node.id,
                    &work, bound.actor(), WORKER_ID,
                ).is_err() {
                    refused = true;
                }
            }
        }
        if refused { Err("artifact receipt pending reconciliation".into()) } else { Ok(()) }
    }).await;
    if !matches!(pending, Ok(Ok(()))) {
        tracing::warn!("plan artifact outbox could not be acknowledged");
    }
}
