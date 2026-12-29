//! Synthetic metadata. The workspace registry canonicalizes the crate's existing
//! src directory. No test writes a file, starts a process or publishes a plan.
use super::*;
use crate::planning::{NAME, PlanProvider, PlanResolver, PlanView, descriptor_digest};
use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
use harw_extension_api::contributors::ToolProvider;
use harw_tools::{ToolCall, ToolName};
use serde_json::json;
use std::sync::{Arc, RwLock, atomic::{AtomicUsize, Ordering}};

struct Owner {
    view: RwLock<Option<Arc<PlanView>>>,
    remaining: AtomicUsize,
}

impl PlanResolver for Owner {
    fn current(&self) -> Option<Arc<PlanView>> {
        self.view.read().unwrap().clone()
    }

    fn admits(&self, _: &PlanView, ctx: &ToolExecutionContext, call: &ToolCall) -> bool {
        ctx.turn_id() == &identity().turn && call.id == identity().call
            && self.remaining.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok()
    }
}

fn context(tenant: &str, workspace: &str, rights: &[Permission]) -> ToolExecutionContext {
    let t = TenantId::from_str(tenant);
    let w = WorkspaceId::from_str(workspace);
    let registry = WorkspaceRegistry::build(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        [WorkspaceRegistration { tenant: t.clone(), workspace: w.clone(), root: "src".into() }],
    ).unwrap();
    let sandbox = SandboxSpec::from_resolved(
        registry.resolve(&t, &w).unwrap(), PermissionSet::from_policy(rights.iter().copied()),
    );
    ToolExecutionContext::new(identity().session, identity().turn, sandbox)
}

fn fixture() -> (ToolExecutionContext, PlanView) {
    let ctx = context("tenant-a", "workspace-a", &[Permission::ReadWorkspace]);
    let id = identity();
    let view = PlanView {
        scope: id.scope,
        session: id.session,
        canonical_root: ctx.sandbox().workspace().canonical_root().into(),
        agent_snapshot: "agent-a".into(),
        projection: id.projection,
        environment: id.environment,
        limits: id.limits,
        inputs: BTreeSet::from(["input.csv".parse().unwrap()]),
        targets: BTreeSet::from(["result.csv".parse().unwrap()]),
        operations: catalog().unwrap(),
        descriptors: descriptor_digest(&environment(), limits()).unwrap(),
        generation: ContentDigest::of(b"first"),
    };
    (ctx, view)
}

fn owner(view: PlanView) -> Arc<Owner> {
    Arc::new(Owner { view: RwLock::new(Some(Arc::new(view))), remaining: AtomicUsize::new(100) })
}

fn mount(ctx: &ToolExecutionContext, source: Arc<Owner>) -> Result<PlanProvider, Refusal> {
    PlanProvider::mount(source, ctx.session_id(), ctx.sandbox(), "agent-a")
}

fn request(p: &PlanProvider) -> ToolCall {
    ToolCall {
        id: identity().call,
        name: ToolName::new(NAME),
        arguments: json!({"action":"validate","revision":p.revision,
            "draft_json":serde_json::to_string(&draft()).unwrap()}),
    }
}

#[test]
fn readonly_discovery_and_validation_produce_no_artifact_or_job() {
    let (ctx, view) = fixture();
    let p = mount(&ctx, owner(view)).unwrap();
    let tools = p.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), NAME);
    assert!(p.executor(&ToolName::new(NAME)).is_some());
    let mut describe = request(&p);
    describe.arguments["action"] = json!("describe");
    describe.arguments["draft_json"] = json!("");
    let schema = p.inspect(&ctx, &describe).unwrap();
    assert_eq!(schema["draft_schema"]["properties"]["nodes"]["items"]["oneOf"]
        .as_array().unwrap().len(), 4);
    assert!(schema["draft_schema"]["$defs"]["predicate"].is_object());
    assert_eq!(p.inspect(&ctx, &request(&p)).unwrap(), json!({
        "contract":"harw.py3.plan.v1","revision":p.revision,"status":"validated",
        "steps":2,"outputs":1,"execution_available":false,"published":false
    }));
}

#[test]
fn effect_names_aliases_and_scope_injection_are_rejected() {
    let (ctx, view) = fixture();
    let p = mount(&ctx, owner(view)).unwrap();
    for name in ["py3.exec", "py3.exec.intrp", "py3.venv", "py3.pip", "py3.result", "node.exec"] {
        let mut call = request(&p);
        call.name = ToolName::new(name);
        assert!(p.executor(&call.name).is_none());
        assert!(p.inspect(&ctx, &call).is_err());
    }
    for (field, value) in [("tenant","tenant-a"),("worker","worker-a"),("action","execute"),
                           ("revision","previous"),("draft_json","{\"schema_version\":1,\"schema_version\":1}")] {
        let mut call = request(&p);
        call.arguments[field] = json!(value);
        assert!(p.inspect(&ctx, &call).is_err());
    }
}

#[test]
fn mismatched_context_never_uses_the_session_resolver() {
    let (ctx, view) = fixture();
    let src = owner(view);
    let p = mount(&ctx, src.clone()).unwrap();
    for bad in [
        context("tenant-b", "workspace-a", &[Permission::ReadWorkspace]),
        context("tenant-a", "workspace-b", &[Permission::ReadWorkspace]),
        context("tenant-a", "workspace-a", &[Permission::WriteWorkspace,Permission::ExecuteProcess]),
        ToolExecutionContext::new(SessionId::from_str("other"), identity().turn, ctx.sandbox().clone()),
    ] {
        assert!(p.inspect(&bad, &request(&p)).is_err());
        assert!(mount(&bad, src.clone()).is_err());
    }
    let mut call = request(&p);
    call.id = ToolCallId::from_str("other");
    assert!(p.inspect(&ctx, &call).is_err());
}

#[test]
fn unknown_descriptors_environment_and_operands_do_not_fall_back() {
    let (ctx, mut view) = fixture();
    view.environment.manifest = ContentDigest::of(b"different python ABI");
    assert!(mount(&ctx, owner(view)).is_err());
    let (_, mut view) = fixture();
    view.descriptors = ContentDigest::of(b"another descriptor set");
    assert!(mount(&ctx, owner(view)).is_err());
    let (_, mut view) = fixture();
    view.operations = Catalog::assemble([]).unwrap();
    assert!(mount(&ctx, owner(view)).is_err());
    let (_, mut view) = fixture();
    view.inputs.clear();
    let p = mount(&ctx, owner(view)).unwrap();
    assert!(p.inspect(&ctx, &request(&p)).is_err());
    let (_, mut view) = fixture();
    view.targets.clear();
    let p = mount(&ctx, owner(view)).unwrap();
    assert!(p.inspect(&ctx, &request(&p)).is_err());
}

#[test]
fn withdrawal_between_checks_or_after_discovery_suppresses_the_response() {
    let (ctx, view) = fixture();
    let src = owner(view);
    let p = mount(&ctx, src.clone()).unwrap();
    src.remaining.store(1, Ordering::SeqCst);
    assert!(matches!(p.inspect(&ctx, &request(&p)), Err(Refusal::StaleReview)));
    *src.view.write().unwrap() = None;
    assert!(p.tools().is_empty());
    assert!(p.executor(&ToolName::new(NAME)).is_none());
    assert!(mount(&ctx, src.clone()).is_err());
    let (_, mut next) = fixture();
    next.projection = ContentDigest::of(b"edited hypotheses");
    next.generation = ContentDigest::of(b"second");
    *src.view.write().unwrap() = Some(Arc::new(next));
    src.remaining.store(100, Ordering::SeqCst);
    let fresh = mount(&ctx, src).unwrap();
    assert!(!p.tool_source_is_current());
    assert!(fresh.inspect(&ctx, &request(&p)).is_err());
    assert!(fresh.inspect(&ctx, &request(&fresh)).is_ok());
}

#[test]
fn regrant_with_unchanged_projection_requires_fresh_discovery() {
    let (ctx, view) = fixture();
    let src = owner(view);
    let first = mount(&ctx, src.clone()).unwrap();
    let old_call = request(&first);
    let (_, mut replacement) = fixture();
    replacement.generation = ContentDigest::of(b"regranted");
    *src.view.write().unwrap() = Some(Arc::new(replacement));
    let current = mount(&ctx, src).unwrap();
    assert_ne!(current.revision, first.revision);
    assert!(matches!(first.inspect(&ctx, &old_call), Err(Refusal::StaleReview)));
    assert!(matches!(current.inspect(&ctx, &old_call), Err(Refusal::WrongRequest)));
    assert!(current.inspect(&ctx, &request(&current)).is_ok());
}

#[test]
fn cancelled_or_wrong_turn_and_replacement_requests_cannot_validate() {
    let (ctx, view) = fixture();
    let src = owner(view);
    assert!(matches!(
        PlanProvider::mount(src.clone(), ctx.session_id(), ctx.sandbox(), "agent-b"),
        Err(Refusal::StaleReview)
    ));
    let p = mount(&ctx, src).unwrap();
    let other = ToolExecutionContext::new(
        ctx.session_id().clone(), TurnId::from_str("turn-b"), ctx.sandbox().clone(),
    );
    assert!(matches!(p.inspect(&other, &request(&p)), Err(Refusal::StaleReview)));
    let mut plan = draft();
    plan.outputs[0].replace_existing = true;
    let mut call = request(&p);
    call.arguments["draft_json"] = json!(serde_json::to_string(&plan).unwrap());
    assert!(matches!(p.inspect(&ctx, &call), Err(Refusal::UnsupportedEffect)));
    let cancelled = ctx.with_cancel(CancelToken::new());
    cancelled.cancel().unwrap().cancel(harw_types::cancel::CancelReason::User);
    assert!(matches!(p.inspect(&cancelled, &request(&p)), Err(Refusal::Cancelled)));
}

#[test]
fn changing_the_reference_ceiling_invalidates_the_old_descriptor() {
    let (ctx, view) = fixture();
    let first = mount(&ctx, owner(view)).unwrap();
    let (_, mut changed) = fixture();
    changed.targets.insert("extra.csv".parse().unwrap());
    let next = mount(&ctx, owner(changed)).unwrap();
    assert_ne!(first.revision, next.revision);
    assert!(next.inspect(&ctx, &request(&first)).is_err());
    assert!(next.inspect(&ctx, &request(&next)).is_ok());
}
