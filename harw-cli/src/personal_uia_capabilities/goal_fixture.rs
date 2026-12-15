//! Exercise the approved Goal path without driving the terminal dialog.
//! The fixture supplies the operator decision. The durable admission, launch
//! pin, membership and workspace checks use the same stores as personal work.

use harw_operations::{OpContext, OpInput, Operation, ServiceMap};
use harw_ops::work_driver::{
    WorkDriverCaller, WorkDriverEnqueueOperation, WorkDriverLaunchFilter, WorkDriverLaunchScope,
    frozen_start_is_current, prepared_goal_is_current, proposed_starts, require_prepared_launch,
};
use harw_plan::{FileGoalStore, GoalStore};
use harw_session_store::{JobListQuery, JobStore};
use harw_types::TurnId;

use super::*;
use crate::chat_work_driver;

pub(crate) struct Admission {
    pub(crate) work: WorkId,
    pub(crate) goals: PathBuf,
    pub(crate) filter: WorkDriverLaunchFilter,
}

pub(crate) fn admit(
    runtime: &tokio::runtime::Runtime,
    home: &Path,
    workspace: &Path,
    device: &DeviceId,
    record: &PersonalUiaRecord,
) -> Result<Admission, Box<dyn std::error::Error>> {
    let target = Arc::new(runtime.block_on(Target::open(
        home,
        device,
        Some(record.instance.instance_id.as_str()),
    ))?);
    assert!(target.record() == record);
    let profile = harw_home::profile_dir(home, target.profile_name())?;
    let jobs = Arc::new(JobStore::new(&profile));
    let local = local_principal(IngressSurface::Tui);
    let spec = runtime_spec(EntryKind::Tui, home, workspace, local.clone());
    let (config, _) = harw_runtime::load_config(&spec)?;
    let plan = crate::plan_tool_config_from_section(&config.harness.tools.plan)?;
    assert!(plan.enabled && plan.persist);
    let sandbox = harw_runtime::root_sandbox(EntryKind::Tui, workspace)?;
    assert!(
        sandbox
            .permissions()
            .contains(harw_authority::Permission::ExecuteProcess)
    );
    let project = harw_home::project::discover_project(workspace, &[])?;
    let goals = harw_home::project::ProjectHome::at(&project)
        .goals_dir()
        .join(crate::DEFAULT_GOAL_SPACE);
    let store = FileGoalStore::new(&goals)?;
    chat_work_driver::real_worker_tests::set_goal(&store).map_err(|error| error.to_string())?;
    let store: Arc<dyn GoalStore> = Arc::new(store);
    let session = SessionId::new();
    let route = record
        .model_route
        .as_ref()
        .ok_or("missing Goal model route")?;
    let origin = DetachedOrigin {
        device: device.clone(),
        owner: owner_fingerprint(target.member())?,
        work: origin::WorkOrigin::new(record, session.clone(), home, workspace)?,
        endpoint: endpoint_fingerprint(&config, route)?,
    };
    target.with_current_work_directory(|directory, current| {
        origin::publish(directory, current, &origin.work)
    })?;
    let filter: WorkDriverLaunchFilter = {
        let home = home.to_path_buf();
        let workspace = workspace.to_path_buf();
        let target = Arc::clone(&target);
        let endpoint = origin.endpoint;
        Arc::new(move |jobs, id| {
            chat_work_driver::personal_activity_route(jobs, &workspace, id)
                .and_then(|bytes| serde_json::from_slice::<DetachedOrigin>(&bytes).ok())
                .is_some_and(|candidate| {
                    candidate.endpoint == endpoint
                        && candidate.work.require_workspace(&home, &workspace)
                        && candidate.check(&target, id).is_ok()
                })
        })
    };
    let mut services = ServiceMap::new();
    services.insert(Arc::clone(&jobs));
    services.insert(Arc::clone(&store));
    services.insert(local);
    services.insert(plan);
    services.insert(Arc::new(WorkDriverCaller::for_uia(None)));
    services.insert(Arc::new(WorkDriverLaunchScope::new(
        sandbox.workspace().clone(),
        Arc::clone(&filter),
    )));
    let ctx = OpContext::new(session, TurnId::new(), sandbox, services);
    let proposals = proposed_starts(&ctx)?;
    let [proposal] = proposals.as_slice() else {
        return Err("expected exactly one startable Goal".into());
    };
    let work = proposal.id.clone();
    let submit = |arguments| {
        runtime.block_on(require_prepared_launch(
            work.clone(),
            WorkDriverEnqueueOperation.run(&ctx, OpInput::model_tool(arguments)),
        ))
    };
    // Without a prepared personal launch the TUI cannot fall back to a direct job.
    assert!(submit(proposal.arguments.clone()).is_err());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    assert!(frozen_start_is_current(&ctx, &work, &proposal.arguments));
    assert!(route_is_current(&spec, route, origin.endpoint));
    target.with_current_work_directory(|directory, current| {
        origin::require_current(directory, current, &origin.work)?;
        origin::link_job(directory, &origin.work, &work)
    })?;
    chat_work_driver::bind_personal_route(home, target.profile_name(), &work, &origin)?;
    chat_work_driver::personal_launcher(home, target.profile_name().to_owned(), workspace)(
        &work,
        WorkDriverLaunchPhase::Prepare,
    )?;
    let mut changed = proposal.arguments.clone();
    changed["expected_goal_revision"] = serde_json::json!(u64::MAX);
    assert!(!frozen_start_is_current(&ctx, &work, &changed));
    assert!(submit(changed).is_err());
    assert!(jobs.list(&JobListQuery::default())?.jobs.is_empty());
    submit(proposal.arguments.clone())?;
    let admitted = jobs.get(&work)?;
    assert!(prepared_goal_is_current(&admitted, store.as_ref()));
    assert!(filter(&jobs, &work));
    assert!(!chat_work_driver::ordinary_activity_matches(
        &jobs, workspace, &work
    ));
    assert!(!chat_work_driver::serve_can_claim(
        &jobs,
        Some(workspace),
        &work
    ));
    assert!(proposed_starts(&ctx)?.is_empty());
    assert_eq!(jobs.list(&JobListQuery::default())?.jobs.len(), 1);
    Ok(Admission {
        work,
        goals,
        filter,
    })
}
