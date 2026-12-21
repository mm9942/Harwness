//! Exercises the Personal Work model handlers against enrolled devices and a
//! durable JobStore. The generic profile handler cannot supply an answer.

use std::sync::OnceLock;

use harw_operations::{OpContext, OpInput, ServiceMap, registry::OperationRegistry};
use harw_ops::work_driver::{WorkDriverLaunchScope, personal::restrict_registry};
use harw_types::TurnId;

use super::*;
use crate::personal_uia_capabilities::activity::{control, control_fixture};

#[test]
fn operator_stop_cannot_cross_the_root_membership_or_running_attempt() -> TestResult {
    let temp = tempfile::tempdir()?;
    let owner = owner_fixture(temp.path())?;
    let home = &owner.home;
    let workspace = temp.path().join("trusted-project");
    fs::create_dir(&workspace)?;
    harw_home::trust::trust_project(home, &workspace)?;
    let device = DeviceId::try_from_str(ORIGIN)?;
    RecordStore::new(&owner.remote.join("host")).next_epoch()?;
    let target = Arc::new(
        owner
            .authhub
            .block_on(Target::open(home, &device, Some(INSTANCE)))?,
    );
    let session = SessionId::new();
    let (id, endpoint) = control_fixture(home, &workspace, &target)?;
    let jobs = Arc::new(JobStore::new(&owner.profile));
    let pinned = Arc::new(OnceLock::from((
        workspace.clone(),
        ContentDigest::of(b"test-root"),
    )));
    let bind = |session, stop| {
        control::bind(
            session,
            home,
            Arc::clone(&target),
            Arc::new(|| true),
            Arc::clone(&pinned),
            endpoint,
            stop,
        )
    };
    assert!(bind(&session, false)?.is_none());
    target.apply_fixture_grant(
        Timestamp::now().checked_add(SignedDuration::from_secs(300))?,
        &[
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
            AssistantCapability::ObserveActivity,
        ],
    )?;
    assert!(bind(&session, true).is_err());
    let mut original = OperationRegistry::new();
    harw_ops::register_work_driver_tools(
        &mut original,
        &harw_plan::PlanToolConfig::enabled_defaults(),
    );
    let observe = bind(&session, false)?;
    let observe_only = restrict_registry(&original, observe.as_ref());
    assert!(observe_only.find_by_name("work_driver.stop").is_none());
    prepare_for_device::set_approval_opt_in(&owner.remote, true)?;
    let scoped = bind(&session, true)?;
    let commands = restrict_registry(&original, scoped.as_ref());
    let status = commands
        .find_by_name("work_driver.status")
        .ok_or("status")?;
    let stop = commands.find_by_name("work_driver.stop").ok_or("stop")?;
    let context = |session: &SessionId| -> TestResult<OpContext> {
        let sandbox = harw_runtime::root_sandbox(harw_runtime::EntryKind::Tui, &workspace)?;
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&jobs));
        services.insert(crate::runtime_entry::local_principal(IngressSurface::Tui));
        let exact = id.clone();
        services.insert(Arc::new(WorkDriverLaunchScope::new(
            sandbox.workspace().clone(),
            Arc::new(move |_, job| job == &exact),
        )));
        Ok(OpContext::new(
            session.clone(),
            TurnId::new(),
            sandbox,
            services,
        ))
    };
    let ctx = context(&session)?;
    let other = context(&SessionId::new())?;
    let read = || OpInput::model_tool(json!({"job_id":id}));
    let cancel = |review: &Value| OpInput::model_tool(json!({"job_id":id,"stop_review":review}));
    let run =
        |op: &Arc<dyn harw_operations::Operation>, args| owner.authhub.block_on(op.run(&ctx, args));
    assert!(owner.authhub.block_on(status.run(&other, read())).is_err());
    assert!(run(stop, read()).is_err());
    let before = run(status, read())?;
    assert!(!before.text.contains("private job details"));
    let ready = before.data.ok_or("no state")?["stop_review"].clone();
    assert!(ready.is_string());
    let claim = jobs.claim(
        &id,
        &ClaimRequest {
            worker_id: "fixture".into(),
            lease_ttl: SignedDuration::from_secs(60),
            now: Timestamp::now(),
        },
    )?;
    assert!(run(stop, cancel(&ready)).is_err());
    let current = run(status, read())?;
    assert!(!current.text.contains(&claim.token.nonce));
    let running = current.data.ok_or("no current state")?["stop_review"].clone();
    assert_ne!(ready, running);
    prepare_for_device::set_approval_opt_in(&owner.remote, false)?;
    assert!(run(stop, cancel(&running)).is_err());
    prepare_for_device::set_approval_opt_in(&owner.remote, true)?;
    assert_eq!(
        jobs.get(&id)?.job.state,
        harw_job_runtime::JobState::Running
    );
    assert!(run(stop, cancel(&running)).is_err());
    let after = run(status, read())?.data.ok_or("no current state")?["stop_review"].clone();
    assert_ne!(after, running);
    let result = run(stop, cancel(&after))?;
    assert_eq!(result.data.ok_or("no stop receipt")?["state"], "cancelled");
    assert!(run(stop, cancel(&after)).is_err());
    assert_eq!(
        jobs.get(&id)?.job.state,
        harw_job_runtime::JobState::Cancelled
    );
    Ok(())
}
