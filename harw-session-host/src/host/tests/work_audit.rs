use super::*;
use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_protocol::dod::ApplicationEvent;
use harw_types::WorkspaceId;

#[tokio::test]
async fn work_observations_require_the_live_creator_and_a_mounted_sink() -> TestResult {
    let gate = Arc::new(Notify::new());
    let fx = fixture_with(|driver| driver.gate = Some(Arc::clone(&gate)))?;
    let identity = dod_phone_identity()?;
    let client = connect(&fx.host, identity.clone()).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(&session, "work", "msg", Cursor::default()))
        .await?;
    wait_for(&mut frames, |frame| {
        matches!(frame, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
    })
    .await?;
    let sink = fx.driver.sink().ok_or("sink")?;
    let mut input = TurnInput {
        session_id: session.clone(),
        text: "work".into(),
        images: vec![],
        files: vec![],
        file_context: String::new(),
        client_msg_id: "msg".into(),
        submitted_by: identity.label.clone(),
        title_seed_human: true,
        actor: identity.actor.clone(),
        origin: identity.connection,
        rewind_before: None,
        rewrite_replacement_id: None,
    };
    assert!(sink.work_audit(&input).is_none());
    let local = Arc::new(crate::dod_read::LocalDodService::new(
        500,
        identity.tenant.clone(),
        Arc::new(|_, _| Err(PortError::Denied("unused".into()))),
        None,
    ));
    fx.host.bind_application_audit(&local);
    input.session_id = SessionId::new();
    assert!(sink.work_audit(&input).is_none());
    input.session_id = session.clone();
    let audit = sink.work_audit(&input).ok_or("work audit")?;
    let tenant = identity.tenant.as_ref().ok_or("tenant")?;
    let workspace = WorkspaceId::try_from_str("audit")?;
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("workspace"))?;
    let registry = WorkspaceRegistry::build(
        dir.path(),
        [WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: "workspace".into(),
        }],
    )?;
    let sandbox = SandboxSpec::from_resolved(
        registry.resolve(tenant, &workspace)?,
        PermissionSet::empty(),
    );
    let callback = harw_tools::ToolExecutionContext::new(session.clone(), TurnId::new(), sandbox)
        .with_work_audit(Some(audit))
        .work_observer()
        .ok_or("observer")?;
    let work = WorkId::new();
    callback(&work, None);
    fx.host
        .revoke_device(identity.device.as_ref().ok_or("device")?);
    callback(&WorkId::new(), None);
    gate.notify_one();
    let window = local
        .application
        .snapshot(fx.host.epoch(), i64::MAX)
        .ok_or("window")?;
    assert_eq!(
        window
            .rows
            .iter()
            .filter(|row| row.event == ApplicationEvent::ToolAdmitted)
            .count(),
        1
    );
    let wire = serde_json::to_string(&window)?;
    for private in [work.as_str(), session.as_str(), "phone-a", "tenant-a"] {
        assert!(!wire.contains(private));
    }
    Ok(())
}

#[tokio::test]
async fn hosted_work_origin_expires_on_detach_even_if_creator_reattaches() -> TestResult {
    let gate = Arc::new(Notify::new());
    let fx = fixture_with(|driver| driver.gate = Some(Arc::clone(&gate)))?;
    let tenant = TenantId::try_from_str("work-tenant")?;
    let identity = scoped(17, PermissionTier::Operator, &tenant);
    let client = connect(&fx.host, identity.clone()).await?;
    let session = client.create(CreateParams::default()).await?.session_id;
    let (_, mut frames) = client.attach(attach(&session, None)).await?;
    client
        .submit(submit(&session, "work", "msg", Cursor::default()))
        .await?;
    let delta = wait_for(&mut frames, |f| {
        matches!(f, SessionFrame::Turn(TurnEvent::AssistantDelta { .. }))
    })
    .await?;
    let SessionFrame::Turn(TurnEvent::AssistantDelta { turn_id, .. }) = delta.frame else {
        return Err("delta".into());
    };
    let sink = fx.driver.sink().ok_or("sink")?;
    let mut input = TurnInput {
        session_id: session.clone(),
        text: "work".into(),
        images: vec![],
        files: vec![],
        file_context: String::new(),
        client_msg_id: "msg".into(),
        submitted_by: identity.label.clone(),
        title_seed_human: true,
        actor: identity.actor.clone(),
        origin: identity.connection,
        rewind_before: None,
        rewrite_replacement_id: None,
    };
    let admission = fx
        .driver
        .admissions
        .lock()
        .map_err(|_| "admissions")?
        .last()
        .cloned()
        .ok_or("execution")?;
    let origin = sink.work_origin(&input).ok_or("origin")?;
    assert!(origin.admits(&session, &turn_id, &tenant, &admission));
    assert!(!origin.admits(&session, &TurnId::new(), &tenant, &admission));
    assert!(!origin.admits(
        &session,
        &turn_id,
        &TenantId::try_from_str("other")?,
        &admission
    ));
    input.client_msg_id = "foreign".into();
    assert!(sink.work_origin(&input).is_none());
    client.detach(session.clone()).await?;
    drop(frames);
    let (_reply, _frames) = client.attach(attach(&session, None)).await?;
    assert!(!origin.admits(&session, &turn_id, &tenant, &admission));
    gate.notify_one();
    wait_idle(&client, &session).await?;
    assert_eq!(fx.driver.turns.load(Ordering::SeqCst), 1);
    Ok(())
}
