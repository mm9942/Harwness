//! Session-private, read-only Python plan inspection. No file, command,
//! approval, worker, publication, or durable plan handles cross this boundary.
use std::{collections::BTreeSet, sync::Arc};

use harw_authority::SandboxSpec;
use harw_extension_api::contributors::ToolProvider;
use harw_python_core::{FileRef, GraphBounds, schema_definitions};
use harw_tools::{
    AdditionalProperties, FunctionToolSpec, JsonSchema, JsonSchemaType as Ty,
    ToolCall, ToolExecutor, ToolExecutorFuture, ToolName, ToolOutput, ToolSpec,
};
use serde_json::{Value, json};

use super::{
    ContentDigest, Draft, ExecutionBounds, JobScope, PathBuf, Permission, Refusal, ResolvedEnv,
    SessionId, ToolExecutionContext, catalog, check,
};

pub const NAME: &str = "py3.plan";
const VERSION: &str = "harw.py3.plan.v1";

/// Immutable trusted metadata. Never deserialize from a tool call. The name
/// sets are authorized planning references only, with no assertion of existence.
pub struct PlanView {
    pub scope: JobScope,
    pub session: SessionId,
    pub canonical_root: PathBuf,
    pub agent_snapshot: String,
    pub projection: ContentDigest,
    pub environment: ResolvedEnv,
    pub limits: ExecutionBounds,
    pub inputs: BTreeSet<FileRef>,
    pub targets: BTreeSet<FileRef>,
    /// Exact owner-approved first-party operation contracts, including effects.
    pub operations: harw_python_core::Catalog,
    pub descriptors: ContentDigest,
    /// Fresh opaque generation for every replacement, including revoke/regrant.
    pub generation: ContentDigest,
}

/// Session owner, backed by authenticated session metadata. Return the
/// same Arc while current. Withdraw on scope, grant, Workbench projection,
/// environment, plan reference set, policy, descriptor or epoch change.
/// Only the host's authorized Workbench revision may be read. Never open a draft path.
pub trait PlanResolver: Send + Sync {
    fn current(&self) -> Option<Arc<PlanView>>;
    /// Independently validate the live actor, session, turn and call.
    fn admits(&self, view: &PlanView, ctx: &ToolExecutionContext, call: &ToolCall) -> bool;
}

fn schema(environment: &ResolvedEnv, limits: ExecutionBounds) -> Result<Value, Refusal> {
    let steps: Vec<_> = catalog()?.iter().map(|op| op.step_schema()).collect();
    let resources = serde_json::to_value(limits.resources)
        .map_err(|_| Refusal::ContextUnavailable)?;
    let fields = resources.as_object().ok_or(Refusal::ContextUnavailable)?;
    let bounds: serde_json::Map<String, Value> = fields.iter().map(|(name, max)| {
        (name.clone(), json!({"type":"integer","minimum":1,"maximum":max}))
    }).collect();
    let graph = limits.graph;
    let cap = GraphBounds::STANDARD;
    if graph.max_draft_bytes > cap.max_draft_bytes || graph.max_steps > cap.max_steps
        || graph.max_outputs > cap.max_outputs || graph.max_depth > cap.max_depth
        || graph.max_fan_in > cap.max_fan_in || graph.max_fan_out > cap.max_fan_out
        || graph.max_arg_bytes > cap.max_arg_bytes
        || graph.max_expression_nodes > cap.max_expression_nodes
        || graph.max_expression_depth > cap.max_expression_depth
    {
        return Err(Refusal::UnsupportedEffect);
    }
    Ok(json!({
        "$defs": schema_definitions(),
        "type":"object", "additionalProperties":false,
        "required":["schema_version","requested_env","nodes","outputs","requested_bounds"],
        "properties":{
            "schema_version":{"const":1},
            "requested_env":{"const":environment.revision.to_string()},
            "nodes":{"type":"array","maxItems":graph.max_steps,"items":{"oneOf":steps}},
            "outputs":{"type":"array","maxItems":graph.max_outputs,"items":{
                "type":"object","additionalProperties":false,"required":["step","target"],
                "properties":{"step":{"type":"string"},"target":{"type":"string"},
                              "replace_existing":{"const":false}}
            }},
            "requested_bounds":{"type":"object","additionalProperties":false,
                "required":fields.keys().collect::<Vec<_>>(),"properties":bounds}
        }
    }))
}

/// Fingerprint the exact generated descriptor document. The owner pins this
/// independently at admission. Never substitute a digest from the request.
pub fn descriptor_digest(environment: &ResolvedEnv, limits: ExecutionBounds) -> Result<ContentDigest, Refusal> {
    let g = limits.graph;
    let bytes = serde_json::to_vec(&(VERSION, schema(environment, limits)?, environment,
        [g.max_draft_bytes, g.max_steps, g.max_outputs, g.max_fan_in, g.max_fan_out,
         g.max_depth, g.max_arg_bytes, g.max_expression_nodes, g.max_expression_depth]))
        .map_err(|_| Refusal::ContextUnavailable)?;
    Ok(ContentDigest::of(&bytes))
}

fn spec(revision: &str) -> ToolSpec {
    let string = |values| JsonSchema {
        schema_type: Some(Ty::String), enum_values: values, ..Default::default()
    };
    let fields = [
        ("action".to_owned(), string(Some(vec![json!("describe"), json!("validate")]))),
        ("revision".to_owned(), string(Some(vec![json!(revision)]))),
        ("draft_json".to_owned(), string(None)),
    ];
    ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(NAME),
        description: "Read-only. Use describe with empty draft_json for the v1 draft schema, then validate with a JSON string. No execution, save or approval.".into(),
        strict: true,
        parameters: JsonSchema {
            schema_type: Some(Ty::Object),
            required: Some(fields.iter().map(|(k, _)| k.clone()).collect()),
            properties: Some(fields.into_iter().collect()),
            additional_properties: Some(Box::new(AdditionalProperties::Bool(false))),
            ..Default::default()
        },
    })
}

fn guard(view: &PlanView, session: &SessionId, sandbox: &SandboxSpec) -> Result<(), Refusal> {
    let workspace = sandbox.workspace();
    if &view.session != session || view.scope.tenant() != workspace.tenant()
        || view.scope.workspace() != workspace.workspace()
        || view.canonical_root.as_path() != workspace.canonical_root()
    {
        return Err(Refusal::ScopeMismatch);
    }
    if !sandbox.permissions().contains(Permission::ReadWorkspace) {
        return Err(Refusal::PermissionMissing(Permission::ReadWorkspace));
    }
    Ok(())
}

#[derive(Clone)]
pub struct PlanProvider {
    owner: Arc<dyn PlanResolver>,
    view: Arc<PlanView>,
    pub(super) revision: String,
}

impl PlanProvider {
    /// Only compose in a session-specific registry after AgentIR admission.
    pub fn mount(
        owner: Arc<dyn PlanResolver>, session: &SessionId, sandbox: &SandboxSpec,
        agent_snapshot: &str,
    ) -> Result<Self, Refusal> {
        let view = owner.current().ok_or(Refusal::ContextUnavailable)?;
        guard(&view, session, sandbox)?;
        if agent_snapshot.is_empty() || view.agent_snapshot != agent_snapshot
            || view.operations != catalog()?
            || view.descriptors != descriptor_digest(&view.environment, view.limits)?
        {
            return Err(Refusal::StaleReview);
        }
        let bytes = serde_json::to_vec(&(VERSION, &view.generation, &view.projection,
            &view.environment, &view.agent_snapshot, &view.descriptors,
            &view.scope, &view.session, &view.inputs, &view.targets))
            .map_err(|_| Refusal::ContextUnavailable)?;
        let provider = Self { owner, view, revision: ContentDigest::of(&bytes).to_string() };
        if !provider.tool_source_is_current() {
            return Err(Refusal::StaleReview);
        }
        Ok(provider)
    }

    fn live(&self, ctx: &ToolExecutionContext, call: &ToolCall) -> Result<(), Refusal> {
        guard(&self.view, ctx.session_id(), ctx.sandbox())?;
        if ctx.cancel().is_some_and(|t| t.is_cancelled()) {
            return Err(Refusal::Cancelled);
        }
        if !self.owner.admits(&self.view, ctx, call) || !self.tool_source_is_current() {
            return Err(Refusal::StaleReview);
        }
        Ok(())
    }

    pub(super) fn inspect(&self, ctx: &ToolExecutionContext, call: &ToolCall) -> Result<Value, Refusal> {
        self.live(ctx, call)?;
        let result = inspect(&self.view, &self.revision, call);
        self.live(ctx, call)?;
        result
    }
}

// The outer ToolCall has already become a Value. Preserve the original
// inner bytes for decode_draft's duplicate-key, length and version checks.
enum Request<'a> {
    Describe,
    Validate(&'a [u8]),
}

fn request<'a>(revision: &str, call: &'a ToolCall) -> Result<Request<'a>, Refusal> {
    let args = call.arguments.as_object().ok_or(Refusal::WrongRequest)?;
    if call.name.as_str() != NAME || args.len() != 3
        || args.get("revision").and_then(Value::as_str) != Some(revision)
    {
        return Err(Refusal::WrongRequest);
    }
    let raw = args.get("draft_json").and_then(Value::as_str).ok_or(Refusal::WrongRequest)?;
    match args.get("action").and_then(Value::as_str) {
        Some("describe") if raw.is_empty() => Ok(Request::Describe),
        Some("validate") if raw.len() <= GraphBounds::STANDARD.max_draft_bytes as usize =>
            Ok(Request::Validate(raw.as_bytes())),
        _ => Err(Refusal::WrongRequest),
    }
}

fn inspect(view: &PlanView, revision: &str, call: &ToolCall) -> Result<Value, Refusal> {
    match request(revision, call)? {
        Request::Describe => Ok(json!({
            "contract":VERSION, "revision":revision, "draft_schema":schema(&view.environment, view.limits)?,
            "unavailable_here":["py3.exec","py3.exec.intrp","py3.pip","py3.venv"],
            "max_draft_bytes":view.limits.graph.max_draft_bytes.min(GraphBounds::STANDARD.max_draft_bytes),
            "execution_available":false, "published":false
        })),
        Request::Validate(bytes) => {
            let checked = check(Draft::Wire(bytes), &view.limits, &view.environment)?;
            if checked.contracts().iter().any(|(id, contract)| {
                view.operations.get(id).is_none_or(|op| op.contract() != contract)
            }) || !checked.requested_files().is_subset(&view.inputs)
                || checked.draft().outputs.iter().any(|o| {
                    o.replace_existing || !view.targets.contains(&o.target)
                })
            {
                return Err(Refusal::UnsupportedEffect);
            }
            Ok(json!({
                "contract":VERSION, "revision":revision, "status":"validated",
                "steps":checked.execution_order().len(), "outputs":checked.draft().outputs.len(),
                "execution_available":false, "published":false
            }))
        }
    }
}

impl ToolProvider for PlanProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        self.tool_source_is_current().then(|| spec(&self.revision)).into_iter().collect()
    }

    fn tool_source_is_current(&self) -> bool {
        self.owner.current().is_some_and(|current| Arc::ptr_eq(&self.view, &current))
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        if name.as_str() == NAME && self.tool_source_is_current() {
            Some(Arc::new(self.clone()))
        } else {
            None
        }
    }
}

impl ToolExecutor for PlanProvider {
    fn execute<'a>(&'a self, ctx: &'a ToolExecutionContext, call: &'a ToolCall)
        -> ToolExecutorFuture<'a>
    {
        Box::pin(async move {
            Ok(match self.inspect(ctx, call) {
                Ok(value) => ToolOutput::json(value),
                Err(Refusal::Cancelled) => return Err(harw_tools::ToolsError::Cancelled),
                Err(Refusal::Plan(_) | Refusal::WrongRequest | Refusal::UnsupportedEffect) =>
                    ToolOutput::error("py3.plan/v1/invalid"),
                Err(_) => ToolOutput::error("py3.plan/v1/unavailable"),
            })
        })
    }
}
