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

use super::{EGRESS_UNAVAILABLE, advisory, triage_egress_ready};
use harw_registry_defaults::profile::DOD_TRIAGE_ROLE_TOOLS;
use harw_tools::{ToolExecutionContext, ToolOutput};
use harw_types::cancel::CancelToken;
use harw_types::{ModelId, ProviderId, ReasoningEffort, SessionId, TurnId};

const DEFAULT_TOKENS: u32 = 4096;
const MAX_CALLS: usize = 6;
const MAX_RESULT_BYTES: usize = 4096;
const MAX_VERDICT_BYTES: usize = 16 * 1024;

type Admission = Arc<dyn Fn() -> bool + Send + Sync>;

enum Scope {
    ReadOnly(harw_authority::SandboxSpec),
    Advisory(Admission),
}

/// One pinned model. Only ordinary PL-100 triage has an execution context.
pub struct DodTriageSpawner {
    provider: Arc<dyn ModelProvider>,
    provider_id: ProviderId,
    model_id: ModelId,
    model_label: String,
    max_tokens: u32,
    effort: Option<ReasoningEffort>,
    scope: Scope,
}

impl DodTriageSpawner {
    /// Resolve the model without root-default or alternate-provider fallback.
    pub fn from_config(
        config: &ResolvedConfig,
        home: &Path,
        resolver: Option<&dyn SecretResolver>,
    ) -> Result<Self, &'static str> {
        Self::configured(config, home, resolver, None)
    }

    /// Build the tool-free variant only for an independently selected, matching
    /// pin. The gateway supplies the exact read-grant check for this owner.
    pub fn advisory_from_config(
        config: &ResolvedConfig,
        home: &Path,
        resolver: Option<&dyn SecretResolver>,
        pin: &str,
        read_granted: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        if !config.dod.dispatch.owner
            || config.dod.effective_watch_mode() != harw_config::DodWatchMode::Triage
            || config.dod.triage.model.as_deref() != Some(pin)
            || config.dod.triage.provider_and_model().is_none()
            || pin.len() > harw_session_store::dod_verdict::MAX_MODEL_CHARS
        {
            return Err("DoD advisory requires an exact configured provider and model");
        }
        let current: Admission = Arc::new(move || read_granted() && triage_egress_ready());
        if !current() {
            return Err(EGRESS_UNAVAILABLE);
        }
        Self::configured(config, home, resolver, Some(current))
    }

    fn configured(
        config: &ResolvedConfig,
        home: &Path,
        resolver: Option<&dyn SecretResolver>,
        advisory: Option<Admission>,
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
        if config
            .models
            .values()
            .filter(|row| row.id == model_id && row.provider == provider_id)
            .nth(1)
            .is_some()
        {
            return Err("triage model is ambiguous");
        }
        let model = config.find_model(&harw_config::ModelRef::new(provider_id, model_id));
        if model.is_none() && !provider.models.iter().any(|id| id == model_id) {
            return Err("triage model is not available on the configured provider");
        }
        let max_tokens = triage.max_tokens.unwrap_or(DEFAULT_TOKENS);
        let (scope, admission) = if let Some(current) = advisory {
            let check = Arc::clone(&current);
            (
                Scope::Advisory(current),
                ExactRequestAdmission::new(move || check()),
            )
        } else {
            if model.is_some_and(|row| row.capabilities.tool_calling == Some(false)) {
                return Err("triage model cannot use required read-only tools");
            }
            let minimum = ModelRequest::new(
                LoadedInstructions::default(),
                Vec::new(),
                ConversationHistory::new(),
                read_tools(None).tools(),
            );
            if u64::from(max_tokens) <= prompt_cost(&minimum) {
                return Err("triage token budget cannot admit the required read-only tools");
            }
            let sandbox = crate::sandbox::root_sandbox(crate::EntryKind::GatewayDream, home)
                .map_err(|_| "triage read-only runtime is unavailable")?;
            (
                Scope::ReadOnly(sandbox),
                ExactRequestAdmission::new(triage_egress_ready),
            )
        };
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
            Some(admission),
        )
        .map_err(|_| "triage provider could not be built with the configured route and budget")?;
        let provider_id = ProviderId::from(provider_id);
        let model_id = ModelId::from(model_id);
        let model_label = format!("{}/{}", provider_id.as_str(), model_id.as_str());
        let mut provider: Arc<dyn ModelProvider> = Arc::from(backend);
        if matches!(&scope, Scope::Advisory(_)) {
            // Use the exact, single-endpoint backend above, never a fallback router.
            if provider
                .pinned_provider_id()
                .is_some_and(|pin| pin != provider_id.as_str())
                || provider
                    .pinned_model_id()
                    .is_some_and(|pin| pin != model_id.as_str())
            {
                return Err("DoD advisory provider pin mismatch");
            }
            provider = Arc::new(harw_core::PinnedModelProvider::new(
                provider,
                Some(provider_id.clone()),
                Some(model_id.clone()),
            ));
        }
        Ok(Self {
            provider,
            provider_id,
            model_id,
            model_label,
            max_tokens,
            effort: triage
                .effort
                .as_deref()
                .and_then(|effort| effort.parse().ok()),
            scope,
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
            scope: Scope::ReadOnly(crate::sandbox::root_sandbox(
                crate::EntryKind::GatewayDream,
                home,
            )?),
        })
    }

    pub(super) fn model_label(&self) -> &str {
        &self.model_label
    }

    #[cfg(test)]
    pub(super) fn test_advisory(&mut self, current: impl Fn() -> bool + Send + Sync + 'static) {
        self.scope = Scope::Advisory(Arc::new(current));
    }

    #[cfg(test)]
    pub(super) fn test_advisory_backend(
        config: &ResolvedConfig,
        home: &Path,
        current: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Self, &'static str> {
        Self::configured(config, home, None, Some(Arc::new(current)))
    }

    pub(super) fn is_advisory(&self) -> bool {
        matches!(&self.scope, Scope::Advisory(_))
    }

    pub(super) fn admitted(&self) -> bool {
        match &self.scope {
            Scope::ReadOnly(_) => triage_egress_ready(),
            Scope::Advisory(current) => current(),
        }
    }

    pub(super) async fn run(
        &self,
        job: &TriageJob,
        snapshot: Option<DodSnapshot>,
        cancel: CancelToken,
    ) -> Result<String, &'static str> {
        let sandbox = match &self.scope {
            Scope::Advisory(_) if snapshot.is_none() => return self.classify(job, cancel).await,
            Scope::Advisory(_) => return Err("DoD advisory cannot accept a snapshot"),
            Scope::ReadOnly(sandbox) => sandbox,
        };
        let snapshot = snapshot.ok_or("triage snapshot unavailable")?;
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
        let context = ToolExecutionContext::new(session, TurnId::new(), sandbox.clone())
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
            let estimated_prompt = prompt_cost(&request);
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

    async fn classify(&self, job: &TriageJob, cancel: CancelToken) -> Result<String, &'static str> {
        if self.provider.pinned_provider_id().as_deref() != Some(self.provider_id.as_str())
            || self.provider.pinned_model_id().as_deref() != Some(self.model_id.as_str())
        {
            return Err("DoD advisory provider pin mismatch");
        }
        let mut request = advisory::request(job);
        request.provider_id = Some(self.provider_id.clone());
        request.model_id = Some(self.model_id.clone());
        request.reasoning_effort = self.effort;
        let budget = u64::from(self.max_tokens);
        let remaining = budget
            .checked_sub(prompt_cost(&request))
            .filter(|tokens| *tokens > 0)
            .and_then(|tokens| u32::try_from(tokens).ok())
            .ok_or("advisory budget exhausted")?;
        request.max_output_tokens = Some(remaining.min(advisory::OUTPUT_TOKENS));
        request.cancel = Some(cancel);
        let response = self.provider.respond(request).await.map_err(|error| {
            if ExactRequestAdmission::is_denied(&error) {
                EGRESS_UNAVAILABLE
            } else {
                "advisory model request failed"
            }
        })?;
        if !response.is_final()
            || response.stop != harw_core::model::StopReason::EndTurn
            || response.usage.fresh_tokens() > budget
        {
            return Err("advisory requires one complete text verdict");
        }
        response
            .message
            .filter(|text| !text.is_empty() && text.len() <= MAX_VERDICT_BYTES)
            .ok_or("missing or oversized advisory verdict")
    }
}

fn prompt_cost(request: &ModelRequest) -> u64 {
    harw_core::context_budget::estimate_request_tokens(
        request,
        &harw_core::context_budget::TokenCalibration::default(),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_triage_model_belongs_to_the_configured_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let mut config = ResolvedConfig::default();
        for name in ["security", "other"] {
            config.providers.insert(
                name.to_owned(),
                toml::from_str(&format!(
                    "name = \"{name}\"\napi = \"openai-chat\"\n\
                     base_url = \"https://{name}.example/v1\"\nauth_header = \"none\"\n"
                ))?,
            );
        }
        let entry = |provider: &str, tools: bool| {
            toml::from_str::<harw_config::ModelToml>(&format!(
                "id = \"small\"\nprovider = \"{provider}\"\n\
                 [capabilities]\ntool_calling = {tools}\n"
            ))
        };
        // The old map holds only the entry of the other provider.
        config
            .models
            .insert("small".to_owned(), entry("other", true)?);
        let row = entry("security", false)?;
        config.model_index.insert(
            harw_config::ModelRef::new("security", "small"),
            harw_config::ModelEntry {
                effective: row.clone(),
                reported: row,
                own_fields: std::collections::BTreeSet::new(),
                file: None,
            },
        );

        config.dod.triage.model = Some("security/small".to_owned());
        assert_eq!(
            DodTriageSpawner::test_advisory_backend(&config, home.path(), || true)
                .map(|spawner| spawner.model_label),
            Ok("security/small".to_owned())
        );
        // Ordinary triage needs tools, which this provider's model refuses.
        assert_eq!(
            DodTriageSpawner::from_config(&config, home.path(), None).err(),
            Some("triage model cannot use required read-only tools")
        );
        config.dod.triage.model = Some("security/unknown".to_owned());
        assert_eq!(
            DodTriageSpawner::test_advisory_backend(&config, home.path(), || true).err(),
            Some("triage model is not available on the configured provider")
        );
        Ok(())
    }
}
