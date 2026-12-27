use super::*;
use harw_instructions::{AgentIdentity, BaselineInstructionsProvider};
use harw_tools::{discovery::TOOL_DISCOVER_NAME, spec::TOOL_DESCRIBE_NAME};

fn guidance_session() -> AgentSession {
    let provider = StubToolProvider::with_names(&[
        TOOL_DISCOVER_NAME,
        TOOL_DESCRIBE_NAME,
        "fs.read",
        "fs.write",
        "plan",
        "work_driver.enqueue",
        "work_driver.status",
        "work_driver.stop",
    ]);
    let baseline = BaselineInstructionsProvider::new(AgentIdentity::new("agent", "workspace"));
    let registry = ExtensionRegistryBuilder::default()
        .tool_provider(provider)
        .instructions_provider(Arc::new(baseline))
        .build();
    let (tx, _) = mpsc::unbounded_channel();
    let mut session = AgentSession::new(AgentRole::Assistant, None, registry, tx)
        .with_activation(SessionActivation::new(ToolProfile::Full));
    session.set_compact_tool_schemas(true);
    session.set_progressive_tool_metadata(true);
    session
}

fn has_tool(request: &ModelRequest, name: &str) -> bool {
    request.tools.iter().any(|spec| spec.name() == name)
}

fn has_rule(request: &ModelRequest, heading: &str) -> bool {
    request
        .instruction_fragments
        .iter()
        .any(|text| text.contains(heading))
}

#[tokio::test]
async fn discovery_keeps_live_workspace_guidance_while_only_the_requested_schema_appears()
-> TestResult {
    let mut session = guidance_session();
    let before = workflow_request(&session).await?;
    assert!(has_tool(&before, TOOL_DISCOVER_NAME));
    assert!(!has_tool(&before, "fs.read"));
    assert!(!has_tool(&before, "work_driver.enqueue"));
    assert!(before.system_prompt.contains("## Goal-driven workflow"));
    assert!(has_rule(&before, "### Governed durable execution"));
    assert!(has_rule(&before, "### Direct implementation"));

    let call = discovery_call(serde_json::json!({"query":"fs.read"}));
    let context = ToolExecutionContext::new(session.id().clone(), TurnId::new(), test_sandbox()?);
    let (page, receipt) = prepare_tool_discovery(&session, context, &call);
    let Some(harw_tools::discovery::ToolDiscoveryResponse::Page(response)) = page.tool_discovery()
    else {
        return Err(TestError::Missing("discovery page"));
    };
    let mut result = ToolCallResult::success(serde_json::to_value(response)?);
    finish_tool_discovery(&mut session, receipt, &mut result);
    assert!(result.is_success());

    let after = workflow_request(&session).await?;
    assert!(has_tool(&after, "fs.read"));
    assert!(!has_tool(&after, "fs.write"));
    assert!(!has_tool(&after, "work_driver.enqueue"));
    assert_eq!(before.system_prompt, after.system_prompt);
    assert_eq!(before.instruction_fragments, after.instruction_fragments);

    // A real policy change must reach both the schema and the instructions.
    session
        .activation_mut()
        .disable_tool(ToolName::new("fs.read"));
    let denied = workflow_request(&session).await?;
    assert!(!has_tool(&denied, "fs.read"));
    assert!(!denied.system_prompt.contains("## Goal-driven workflow"));
    assert!(!has_rule(&denied, "### Governed durable execution"));
    assert!(!has_rule(&denied, "### Direct implementation"));
    Ok(())
}
