use harw_protocol::agent_tools::{
    BoundToolCall, RuntimeBinding, RuntimeInstanceId, ToolScope, digest,
};
use harw_protocol::session_wire::ToolCallParams;
use harw_types::{ContentDigest, NodeId, SessionId, TenantId, ToolCallId, TurnId, WorkspaceId};
use serde_json::json;

#[test]
fn binding_digest_commits_to_arguments_grant_workspace_and_caller()
-> Result<(), Box<dyn std::error::Error>> {
    let scope = ToolScope {
        node: NodeId::try_from_str("destination")?,
        node_key: ContentDigest::of(b"destination key"),
        caller: NodeId::try_from_str("source-agent")?,
        caller_key: ContentDigest::of(b"caller key"),
        agent: "agent:issued".into(),
        runtime: RuntimeBinding::StandaloneSession {
            instance: RuntimeInstanceId::new(),
        },
        tenant: TenantId::try_from_str("tenant")?,
        session: SessionId::new(),
        workspace: WorkspaceId::try_from_str("exports")?,
        host_epoch: 7,
        connection: 11,
        publication: None,
        policy: ContentDigest::of(b"trusted policy"),
        grant_revision: 23,
        descriptors: ContentDigest::of(b"served descriptors"),
    };
    let call = ToolCallParams {
        session_id: scope.session.clone(),
        turn_id: TurnId::new(),
        call_id: ToolCallId::new(),
        tool_name: "fs.read".into(),
        arguments: json!({"b": {"y": true, "x": false}, "a": "file"}),
        parent_call_id: None,
    };
    let bound = BoundToolCall::new(&scope, call.clone())?;
    assert!(bound.matches(&scope)?);
    let mut reordered = call.clone();
    reordered.arguments = serde_json::from_str(r#"{"a":"file","b":{"x":false,"y":true}}"#)?;
    assert_eq!(bound.digest, BoundToolCall::new(&scope, reordered)?.digest);
    let mut changed_args = bound.clone();
    changed_args.call.arguments["a"] = json!("other");
    assert!(!changed_args.matches(&scope)?);
    let mut changed = scope.clone();
    changed.workspace = WorkspaceId::try_from_str("other")?;
    assert!(!bound.matches(&changed)?);
    changed = scope.clone();
    changed.grant_revision += 1;
    assert!(!bound.matches(&changed)?);
    changed = scope.clone();
    changed.caller_key = ContentDigest::of(b"foreign key");
    assert!(!bound.matches(&changed)?);
    changed = scope.clone();
    changed.descriptors = ContentDigest::of(b"alternate schema");
    assert_ne!(digest(&scope)?, digest(&changed)?);
    Ok(())
}
