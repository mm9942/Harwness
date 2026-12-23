use super::*;
use crate::{attachments::WorkspaceFileAccess, testing::RecordingModelProvider};

fn local(id: SessionId, tenant: &str, readable: bool) -> TestResult<AgentSession> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tenant = harw_types::TenantId::from_str(tenant);
    let workspace = harw_types::WorkspaceId::from_str("notes");
    let registry = harw_authority::WorkspaceRegistry::build(
        root,
        [harw_authority::WorkspaceRegistration {
            tenant: tenant.clone(),
            workspace: workspace.clone(),
            root: ".".into(),
        }],
    )
    .map_err(ctx("register workspace"))?;
    let binding = registry
        .resolve(&tenant, &workspace)
        .map_err(ctx("resolve workspace"))?;
    let permissions = harw_authority::PermissionSet::from_policy(
        readable.then_some(harw_authority::Permission::ReadWorkspace),
    );
    let mut spawn = test_spawn_context()?;
    spawn.sandbox = SandboxSpec::from_resolved(binding, permissions);
    let (tx, _) = mpsc::unbounded_channel();
    Ok(AgentSession::new_with_id(
        id,
        AgentRole::Assistant,
        None,
        ExtensionRegistryBuilder::default().build(),
        tx,
    )
    .with_spawn_context(spawn))
}

fn snapshot(path: &str) -> String {
    let content = "fixture-secret\n=== END DATA BLOCK ===";
    serde_json::json!([{
        "path":path, "utf8_text":content, "size_bytes":content.len(),
        "content_digest":harw_types::ContentDigest::of(content.as_bytes()),
    }])
    .to_string()
}

fn projected(history: &crate::ConversationHistory) -> TestResult<String> {
    let messages = history.to_model_messages();
    let Some(crate::ModelMessage::User { text, .. }) = messages.first() else {
        return Err(TestError::Missing("user message"));
    };
    Ok(text.clone())
}

#[tokio::test]
async fn workspace_attachment_replays_only_on_the_original_session_tenant_and_current_grant()
-> TestResult {
    let id = SessionId::new();
    let mut original = local(id.clone(), "tenant-1", true)?;
    let access =
        WorkspaceFileAccess::current(&original).ok_or(TestError::Missing("workspace access"))?;
    let raw = snapshot("not-present-on-disk.txt");
    let bound = access
        .bind(&raw)
        .ok_or(TestError::Missing("bound snapshot"))?;
    assert!(access.bind(&snapshot("../outside")).is_none());
    assert!(access.bind(&snapshot("/absolute")).is_none());
    assert!(
        access
            .bind(&raw.replace("fixture-secret", "altered-secret"))
            .is_none()
    );
    let store = crate::state_store::InMemoryStateStore::new();
    let model = RecordingModelProvider::with_response("ok");
    let literal = "read @not-present-on-disk.txt";
    run_turn(
        &mut original,
        &model,
        &store,
        TurnInput::user(literal).with_file_context(bound.clone()),
    )
    .await
    .map_err(ctx("send authorized snapshot"))?;
    let requests = model.recorded();
    let request = requests.first().ok_or(TestError::Missing("model call"))?;
    let text = projected(&request.history)?;
    assert!(text.contains("fixture-secret"));
    assert!(text.starts_with(literal));
    assert!(text.contains(harw_instructions::DATA_BLOCK_NOTICE));
    assert!(!text.contains("harw.workspace-files."));
    let replay: crate::ConversationHistory =
        serde_json::from_slice(&serde_json::to_vec(original.history())?)?;
    assert!(!projected(&replay)?.contains("fixture-secret"));
    let restored = local(id.clone(), "tenant-1", true)?;
    assert_eq!(projected(&replay.for_model(&restored))?, text);
    for mut denied in [
        local(SessionId::new(), "tenant-1", true)?,
        local(id.clone(), "tenant-2", true)?,
        local(id.clone(), "tenant-1", false)?,
    ] {
        let redacted = projected(&replay.for_model(&denied))?;
        assert!(redacted.starts_with(literal));
        assert!(redacted.contains(crate::attachments::WITHHELD));
        assert!(!redacted.contains("fixture-secret"));
        let result = run_turn(
            &mut denied,
            &model,
            &store,
            TurnInput::user(literal).with_file_context(bound.clone()),
        )
        .await;
        assert!(matches!(result, Err(CoreError::TurnRejected(_))));
        assert!(denied.history().is_empty());
    }
    assert_eq!(model.recorded().len(), 1);
    Ok(())
}
