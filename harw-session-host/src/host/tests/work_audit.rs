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
