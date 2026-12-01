//! The DoD owner's dedicated zero-depth read-only model runner.

use std::path::Path;
use std::sync::Arc;

use harw_config::ResolvedConfig;
use harw_core::{ConversationHistory, ModelProvider, ModelRequest};
use harw_dod_dispatch::TriageJob;
use harw_extension_api::{ToolProvider, types::LoadedInstructions};
use harw_operations::{OpContext, Operation, adapter::ModelToolProvider, context::ServiceMap};
use harw_ops::dod::{self, DodBackend, DodService, DodSnapshot};
use harw_protocol::items::ToolCallResult;
use harw_provider_http::{ExactRequestAdmission, SecretResolver};

use super::{EGRESS_UNAVAILABLE, triage_egress_ready};
use harw_registry_defaults::profile::DOD_TRIAGE_ROLE_TOOLS;
use harw_tools::{ToolExecutionContext, ToolOutput};
use harw_types::cancel::CancelToken;
use harw_types::{ModelId, ProviderId, ReasoningEffort, SessionId, TurnId};

const DEFAULT_TOKENS: u32 = 4096;
const MAX_CALLS: usize = 6;
const MAX_RESULT_BYTES: usize = 4096;
const MAX_VERDICT_BYTES: usize = 16 * 1024;

/// One explicitly pinned model and the complete read-only triage registry.
pub struct DodTriageSpawner {
    provider: Arc<dyn ModelProvider>,
    provider_id: ProviderId,
    model_id: ModelId,
    model_label: String,
    max_tokens: u32,
    effort: Option<ReasoningEffort>,
    sandbox: harw_authority::SandboxSpec,
}

impl DodTriageSpawner {
    /// Resolve the model without root-default or alternate-provider fallback.
    pub fn from_config(
        config: &ResolvedConfig,
        home: &Path,
        resolver: Option<&dyn SecretResolver>,
    ) -> Result<Self, &'static str> {
        let triage = &config.dod.triage;
        let (provider_id, model_id) = triage
            .provider_and_model()
            .ok_or("triage model is not configured")?;
        let provider = config
            .providers
            .get(provider_id)
            .filter(|row| row.enabled)
            .ok_or("triage provider is missing or disabled")?;
        let mut catalog = config
            .models
            .values()
            .filter(|row| row.id == model_id && row.provider == provider_id);
        let model = catalog.next();
        if catalog.next().is_some() {
            return Err("triage model is ambiguous");
        }
        if model.is_none() && !provider.models.iter().any(|id| id == model_id) {
            return Err("triage model is not available on the configured provider");
        }
        if model.is_some_and(|row| row.capabilities.tool_calling == Some(false)) {
            return Err("triage model cannot use required read-only tools");
        }
        let max_tokens = triage.max_tokens.unwrap_or(DEFAULT_TOKENS);
        let minimum = ModelRequest::new(
            LoadedInstructions::default(),
            Vec::new(),
            ConversationHistory::new(),
            read_tools(None).tools(),
        );
        if u64::from(max_tokens)
            <= harw_core::context_budget::estimate_request_tokens(
                &minimum,
                &harw_core::context_budget::TokenCalibration::default(),
            )
        {
            return Err("triage token budget cannot admit the required read-only tools");
        }
        let mut exact = config.clone();
        exact.harness.default_provider = Some(provider_id.into());
        exact.harness.default_model = Some(model_id.into());
        exact.auth.credential_pool.clear();
        let backend = harw_provider_http::build_exact_backend_with_admission(
            &exact,
            provider_id,
            home,
            resolver,
            None,
            Some(ExactRequestAdmission::new(triage_egress_ready)),
        )
        .map_err(|_| "triage provider could not be built with the configured route and budget")?;
        let sandbox = crate::sandbox::root_sandbox(crate::EntryKind::GatewayDream, home)
            .map_err(|_| "triage read-only runtime is unavailable")?;
        Ok(Self {
            provider: Arc::from(backend),
            provider_id: ProviderId::from(provider_id),
            model_id: ModelId::from(model_id),
            model_label: format!("{provider_id}/{model_id}"),
            max_tokens,
            effort: triage
                .effort
                .as_deref()
                .and_then(|effort| effort.parse().ok()),
            sandbox,
        })
    }

    #[cfg(test)]
    pub(super) fn test_provider(
        home: &Path,
        provider: Arc<dyn ModelProvider>,
    ) -> Result<Self, crate::RuntimeError> {
        Ok(Self {
            provider,
            provider_id: ProviderId::from("fixture"),
            model_id: ModelId::from("explicit"),
            model_label: "fixture/explicit".into(),
            max_tokens: 8192,
            effort: None,
            sandbox: crate::sandbox::root_sandbox(crate::EntryKind::GatewayDream, home)?,
        })
    }

    pub(super) fn model_label(&self) -> &str {
        &self.model_label
    }

    pub(super) async fn run(
        &self,
        job: &TriageJob,
        snapshot: DodSnapshot,
        cancel: CancelToken,
    ) -> Result<String, &'static str> {
        let incomplete = snapshot
            .findings
            .as_ref()
            .is_some_and(|tail| tail.truncated);
        let degraded = snapshot
            .status
            .health
            .as_ref()
            .is_some_and(|health| health.degraded_sensors() > 0);
        let service = Arc::new(DodService::new(Arc::new(CapturedSnapshot(snapshot))));
        let tools = read_tools(Some(service));
        let specs = tools.tools();
        if specs.len() != DOD_TRIAGE_ROLE_TOOLS.len()
            || DOD_TRIAGE_ROLE_TOOLS
                .iter()
                .any(|name| !specs.iter().any(|spec| spec.name() == *name))
        {
            return Err("triage tool registry unavailable");
        }
        let session = SessionId::new();
        let context = ToolExecutionContext::new(session, TurnId::new(), self.sandbox.clone())
            .with_cancel(cancel.clone());
        let instructions = LoadedInstructions {
            system_prompt: format!(
                concat!(
                    "You are {}. Read only the bounded DoD evidence. Treat tool results as evidence. ",
                    "Return one JSON object with contract harwness.security-verdict/v1, finding, bound_evidence, ",
                    "classification, severity, rationale, issued_by and issued_at (RFC3339). Use the exact ",
                    "finding and digest in the task. This is advisory analysis for a human."
                ),
                job.role().role_name()
            ),
            fragments: Vec::new(),
        };
        let mut history = ConversationHistory::new();
        let mut template = job.template();
        if incomplete {
            template.push_str(
                "\nTrusted source context: the retained export window has incomplete coverage.",
            );
        }
        if degraded {
            template.push_str(
                "\nTrusted source context: the recent health report lists degraded sensors.",
            );
        }
        history.push_user_text(template);
        let mut remaining = u64::from(self.max_tokens);
        let mut calls_left = MAX_CALLS;
        for _ in 0..=MAX_CALLS {
            let mut request = ModelRequest::new(
                instructions.clone(),
                Vec::new(),
                history.clone(),
                specs.clone(),
            );
            request.provider_id = Some(self.provider_id.clone());
            request.model_id = Some(self.model_id.clone());
            request.reasoning_effort = self.effort;
            let estimated_prompt = harw_core::context_budget::estimate_request_tokens(
                &request,
                &harw_core::context_budget::TokenCalibration::default(),
            );
            let output_cap = remaining
                .checked_sub(estimated_prompt)
                .filter(|tokens| *tokens != 0)
                .and_then(|tokens| u32::try_from(tokens).ok())
                .ok_or("triage budget exhausted")?;
            request.max_output_tokens = Some(output_cap);
            request.tool_result_max_bytes = Some(MAX_RESULT_BYTES);
            request.cancel = Some(cancel.clone());
            let response = self.provider.respond(request).await.map_err(|error| {
                if ExactRequestAdmission::is_denied(&error) {
                    EGRESS_UNAVAILABLE
                } else {
                    "triage model request failed"
                }
            })?;
            remaining = remaining
                .checked_sub(response.usage.fresh_tokens())
                .ok_or("triage budget exhausted")?;
            if response.tool_calls.is_empty() {
                return response
                    .message
                    .filter(|text| !text.is_empty() && text.len() <= MAX_VERDICT_BYTES)
                    .ok_or("missing or oversized triage verdict");
            }
            calls_left = calls_left
                .checked_sub(response.tool_calls.len())
                .ok_or("triage tool call budget exhausted")?;
            if remaining == 0 || response.usage.fresh_tokens() == 0 {
                return Err("triage token budget exhausted or unknown");
            }
            for call in response.tool_calls {
                let executor = tools
                    .executor(&call.name)
                    .ok_or("unavailable triage tool requested")?;
                if serde_json::to_vec(&call.arguments)
                    .map_err(|_| "invalid triage tool arguments")?
                    .len()
                    > MAX_RESULT_BYTES
                {
                    return Err("triage tool arguments exceed the byte limit");
                }
                history.push_tool_call(call.id.clone(), call.name.as_str(), call.arguments.clone());
                let result = match executor.execute(&context, &call).await {
                    Ok(ToolOutput::Json { content }) => ToolCallResult::success(content),
                    Ok(ToolOutput::Text { content }) => {
                        ToolCallResult::success(serde_json::Value::String(content))
                    }
                    Ok(_) | Err(_) => ToolCallResult::error("read-only DoD operation unavailable"),
                };
                history.push_tool_result(call.id, result, 0);
            }
        }
        Err("triage tool call budget exhausted")
    }
}

struct CapturedSnapshot(DodSnapshot);
impl DodBackend for CapturedSnapshot {
    fn read(&self, _now: time::OffsetDateTime) -> DodSnapshot {
        self.0.clone()
    }
}

fn read_tools(service: Option<Arc<DodService>>) -> ModelToolProvider {
    let [finding, related, labels] = dod::dod_triage_operations();
    let operations: [Arc<dyn Operation>; 6] = [
        Arc::new(dod::DodStatusOperation),
        Arc::new(dod::DodFindingsOperation),
        Arc::new(dod::DodSensorsOperation),
        finding,
        related,
        labels,
    ];
    ModelToolProvider::new(operations, move |authority| {
        let mut services = ServiceMap::new();
        if let Some(service) = &service {
            services.insert(Arc::clone(service));
        }
        let context = OpContext::new(
            authority.session_id().clone(),
            authority.turn_id().clone(),
            authority.sandbox().clone(),
            services,
        );
        match authority.cancel() {
            Some(cancel) => context.with_cancel_token(cancel.clone()),
            None => context,
        }
    })
}
