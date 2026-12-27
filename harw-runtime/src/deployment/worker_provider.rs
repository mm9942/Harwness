//! Text-only model exchange for an explicitly exported LocalBroker route.

use harw_core::model::StopReason;
use harw_core::{ConversationHistory, ModelRequest, ModelResponse};
use harw_extension_api::LoadedInstructions;
use harw_protocol::items::{ContentPart, TurnItem};
use harw_types::TokenUsage;
use serde::{Deserialize, Serialize};

const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_MESSAGES: usize = 128;
const MAX_FRAGMENTS: usize = 64;
const MAX_ROUNDS: u32 = 8;
const MAX_TOKENS: u64 = 32_768;

/// Bounded, content-free refusal reasons on the worker model channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, harw_macros::HarwError)]
pub enum WorkerProviderError {
    #[msg("the worker model route supports text only")]
    Unsupported,
    #[msg("worker model payload exceeds its bounds")]
    Bounds,
    #[msg("worker model request is out of sequence")]
    Sequence,
    #[msg("worker model budget is exhausted or unavailable")]
    Budget,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "snake_case", deny_unknown_fields)]
enum WorkerMessage {
    User { text: String },
    Assistant { text: String },
}

impl WorkerMessage {
    fn text(&self) -> &str {
        match self {
            Self::User { text } | Self::Assistant { text } => text,
        }
    }
}

/// Model input without any authority, model route or external file reference.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPrompt {
    system: String,
    fragments: Vec<String>,
    messages: Vec<WorkerMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
}

fn text_content(parts: &[ContentPart]) -> Result<String, WorkerProviderError> {
    let mut text = String::new();
    for part in parts {
        let ContentPart::Text { text: part } = part else {
            return Err(WorkerProviderError::Unsupported);
        };
        if text.len().saturating_add(part.len()) > MAX_TEXT_BYTES {
            return Err(WorkerProviderError::Bounds);
        }
        text.push_str(part);
    }
    Ok(text)
}

impl WorkerPrompt {
    /// Copies the exact supported parts of one worker request.
    ///
    /// # Errors
    /// The request uses capabilities unavailable on this route, or is oversized.
    pub fn from_request(request: &ModelRequest) -> Result<Self, WorkerProviderError> {
        if !request.tools.is_empty()
            || !request.context.is_empty()
            || request.provider_id.is_some()
            || request.model_id.is_some()
            || request.reasoning_effort.is_some()
        {
            return Err(WorkerProviderError::Unsupported);
        }
        if request.history.items().len() > MAX_MESSAGES
            || request.instruction_fragments.len() > MAX_FRAGMENTS
        {
            return Err(WorkerProviderError::Bounds);
        }
        let messages = request
            .history
            .items()
            .iter()
            .map(|message| match message {
                TurnItem::UserMessage(message)
                    if message.files.is_empty() && message.file_context.is_empty() =>
                {
                    Ok(WorkerMessage::User {
                        text: text_content(&message.content)?,
                    })
                }
                TurnItem::BackgroundResult(item) => Ok(WorkerMessage::User {
                    text: harw_core::ConversationHistory::render_background_data(item)
                        .ok_or(WorkerProviderError::Unsupported)?,
                }),
                TurnItem::AssistantMessage(message) => Ok(WorkerMessage::Assistant {
                    text: text_content(&message.content)?,
                }),
                _ => Err(WorkerProviderError::Unsupported),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let prompt = Self {
            system: request.system_prompt.clone(),
            fragments: request.instruction_fragments.clone(),
            messages,
            data: request.data_block.clone(),
            max_output_tokens: request.max_output_tokens,
        };
        prompt.check_bounds()?;
        Ok(prompt)
    }

    fn check_bounds(&self) -> Result<(), WorkerProviderError> {
        let size = self
            .messages
            .iter()
            .map(|m| m.text().len())
            .chain(self.fragments.iter().map(String::len))
            .chain([self.system.len(), self.data.as_ref().map_or(0, String::len)])
            .fold(0usize, usize::saturating_add);
        if self.messages.is_empty()
            || self.messages.len() > MAX_MESSAGES
            || self.fragments.len() > MAX_FRAGMENTS
            || size > MAX_TEXT_BYTES
            || self.max_output_tokens == Some(0)
        {
            return Err(WorkerProviderError::Bounds);
        }
        Ok(())
    }

    fn into_request(self) -> ModelRequest {
        let mut history = ConversationHistory::new();
        for message in self.messages {
            match message {
                WorkerMessage::User { text } => {
                    history.push_user_text(text);
                }
                WorkerMessage::Assistant { text } => {
                    history.push_assistant_text(text, None);
                }
            }
        }
        let mut request = ModelRequest::new(
            LoadedInstructions {
                system_prompt: self.system,
                fragments: self.fragments,
            },
            Vec::new(),
            history,
            Vec::new(),
        );
        request.data_block = self.data;
        request.max_output_tokens = self.max_output_tokens;
        request
    }
}

/// Bounded text reply. Provider error details stay in the parent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTextReply {
    message: String,
    usage: TokenUsage,
    stop: StopReason,
}

impl WorkerTextReply {
    /// Restores an SDK model response without adding unsupported capabilities.
    ///
    /// # Errors
    /// The transported reply exceeds the text limit.
    pub fn into_response(self) -> Result<ModelResponse, WorkerProviderError> {
        if self.message.len() > MAX_TEXT_BYTES {
            return Err(WorkerProviderError::Bounds);
        }
        Ok(ModelResponse {
            message: Some(self.message),
            usage: self.usage,
            stop: self.stop,
            ..ModelResponse::default()
        })
    }
}

struct ModelCharge {
    number: u32,
    reserve: u64,
    output_cap: u32,
}

/// Single-flight, cumulative model budget for the exact parent-owned attempt.
pub struct WorkerModelMeter {
    available: u64,
    next: u32,
    pending: Option<ModelCharge>,
    output_cap: u32,
    observed_fresh_tokens: u64,
}

impl WorkerModelMeter {
    /// Starts with the already admitted child's remaining token budget.
    ///
    /// # Errors
    /// A finite, nonzero model budget is required.
    pub fn new(available: u64) -> Result<Self, WorkerProviderError> {
        if available == 0 {
            return Err(WorkerProviderError::Budget);
        }
        Ok(Self {
            available: available.min(MAX_TOKENS),
            next: 1,
            pending: None,
            output_cap: 4096,
            observed_fresh_tokens: 0,
        })
    }

    /// Intersects the attempt's per-round ceiling with the pinned route.
    #[must_use]
    pub fn with_output_cap(mut self, output_cap: u32) -> Self {
        self.output_cap = self.output_cap.min(output_cap);
        self
    }

    /// The provider-side usage measured independently of the worker result.
    #[must_use]
    pub const fn observed_fresh_tokens(&self) -> u64 {
        self.observed_fresh_tokens
    }

    /// Admits the next request and caps generation from the remaining budget.
    ///
    /// # Errors
    /// An unordered, concurrent, oversized, or unbudgeted request.
    pub fn admit(
        &mut self,
        number: u32,
        prompt: WorkerPrompt,
    ) -> Result<ModelRequest, WorkerProviderError> {
        if number != self.next || self.pending.is_some() || number > MAX_ROUNDS {
            return Err(WorkerProviderError::Sequence);
        }
        prompt.check_bounds()?;
        let mut request = prompt.into_request();
        let estimated = harw_core::context_budget::estimate_request_tokens(
            &request,
            // Charge a full token for each estimated payload byte. Exact
            // provider framing and externally billed usage remain separate.
            &harw_core::context_budget::TokenCalibration::with_bytes_per_token(1.0),
        );
        let output_cap = self
            .available
            .checked_sub(estimated)
            .and_then(|remaining| u32::try_from(remaining).ok())
            .map(|remaining| {
                remaining
                    .min(self.output_cap)
                    .min(request.max_output_tokens.unwrap_or(u32::MAX))
            })
            .filter(|cap| *cap != 0)
            .ok_or(WorkerProviderError::Budget)?;
        request.max_output_tokens = Some(output_cap);
        let reserve = estimated + u64::from(output_cap);
        self.available -= reserve;
        self.pending = Some(ModelCharge {
            number,
            reserve,
            output_cap,
        });
        self.next += 1;
        Ok(request)
    }

    /// Charges observed usage and returns only a supported reply.
    ///
    /// # Errors
    /// The active request differs, its usage exceeds the grant, or the model
    /// produced tools, reasoning blocks, or an oversized response.
    pub fn complete(
        &mut self,
        number: u32,
        response: ModelResponse,
    ) -> Result<WorkerTextReply, WorkerProviderError> {
        let Some(active) = self.pending.take() else {
            return Err(WorkerProviderError::Sequence);
        };
        if active.number != number {
            return Err(WorkerProviderError::Sequence);
        }
        self.observed_fresh_tokens = self
            .observed_fresh_tokens
            .saturating_add(response.usage.fresh_tokens());
        if response.usage.output_tokens > u64::from(active.output_cap) {
            return Err(WorkerProviderError::Budget);
        }
        let spent = response
            .usage
            .prompt_tokens()
            .saturating_add(response.usage.output_tokens);
        self.available = self
            .available
            .checked_sub(spent.saturating_sub(active.reserve))
            .ok_or(WorkerProviderError::Budget)?;
        if spent == 0 {
            // A provider with unknown accounting gets no second effect.
            self.available = 0;
        }
        if !response.tool_calls.is_empty() || response.reasoning.is_some() {
            return Err(WorkerProviderError::Unsupported);
        }
        let message = response.message.ok_or(WorkerProviderError::Unsupported)?;
        if message.len() > MAX_TEXT_BYTES {
            return Err(WorkerProviderError::Bounds);
        }
        Ok(WorkerTextReply {
            message,
            usage: response.usage,
            stop: response.stop,
        })
    }
}

/// Builds the export factory from this runtime's actual model source.
/// Unsupported embedding overrides cannot be certified as single-dispatch.
pub(crate) fn parent_export_factory(
    config: std::sync::Arc<harw_config::ResolvedConfig>,
    home: std::path::PathBuf,
    resolver: Option<std::sync::Arc<dyn harw_provider_http::SecretResolver + Send + Sync>>,
    echo: Option<std::sync::Arc<dyn harw_core::ModelProvider>>,
    configured: bool,
) -> Option<harw_core::child_backend::ChildModelExportFactory> {
    use harw_core::child_backend::ChildModelRoute;
    use std::sync::Arc;

    if let Some(provider) = echo {
        return Some(Arc::new(move |_, _| {
            Some(ChildModelRoute {
                provider: provider.clone(),
                provider_id: None,
                model_id: None,
                output_cap: 4096,
            })
        }));
    }
    if !configured {
        return None;
    }
    Some(Arc::new(move |record, admission| {
        configured_export(&config, &home, resolver.clone(), record, admission)
    }))
}

struct CapturedCredential(secrecy::SecretString);

impl harw_provider_http::SecretResolver for CapturedCredential {
    fn resolve(&self, reference: &str) -> Result<secrecy::SecretString, String> {
        if reference == "local-worker-provider" {
            Ok(self.0.clone())
        } else {
            Err("unknown local credential binding".into())
        }
    }
}

fn configured_export(
    config: &std::sync::Arc<harw_config::ResolvedConfig>,
    home: &std::path::Path,
    resolver: Option<std::sync::Arc<dyn harw_provider_http::SecretResolver + Send + Sync>>,
    record: &harw_core::child_controller::ChildRecord,
    admission: harw_core::child_backend::ChildModelAdmission,
) -> Option<harw_core::child_backend::ChildModelRoute> {
    use harw_core::child_backend::ChildModelRoute;
    use harw_provider_http::{ExactRequestAdmission, SecretResolver, resolve_provider_credential};
    use harw_types::{ContentDigest, ModelId, ProviderId};
    use secrecy::ExposeSecret as _;
    use std::sync::Arc;

    let provider_id = record.provider.as_deref()?;
    let selected = record.model.as_deref()?;
    let provider = config.providers.get(provider_id)?;
    if !provider.enabled
        || !provider.base_url.starts_with("https://")
        || provider.allow_insecure_lan
        || provider.auth.is_none()
        || provider.api_key.is_some()
        || !provider.headers.is_empty()
    {
        return None;
    }
    let model = crate::assembly::sole_model_of(config, provider_id, selected)?;
    if model.reasoning {
        return None;
    }
    let output_cap = u32::try_from(model.max_tokens.unwrap_or(4096).min(4096)).ok()?;
    if output_cap == 0 {
        return None;
    }

    // Validate the complete URL before capturing the worker credential.
    // This export keeps its stricter HTTPS-only requirement above.
    ExactRequestAdmission::effective_endpoint(provider).ok()?;
    let credential = resolve_provider_credential(
        provider,
        &config.env_layer,
        Some(home),
        resolver.as_deref().map(|r| r as &dyn SecretResolver),
    )
    .ok()??;
    let revision = ContentDigest::of(credential.expose_secret().as_bytes());
    let captured = CapturedCredential(credential);
    // Construct exactly one backend for the admitted route and credential.
    // The configuration remains private to this process.
    let mut exact = config.as_ref().clone();
    exact.harness.default_provider = Some(provider_id.into());
    exact.harness.default_model = Some(model.id.clone());
    exact.providers.get_mut(provider_id)?.auth = Some(harw_config::SecretRef::Secrets(
        "local-worker-provider".into(),
    ));

    let source = config.clone();
    let source_provider = provider_id.to_owned();
    let source_home = home.to_path_buf();
    let exact_admission = ExactRequestAdmission::new(move || {
        if !admission() {
            return false;
        }
        let current = source.providers.get(&source_provider).and_then(|provider| {
            resolve_provider_credential(
                provider,
                &source.env_layer,
                Some(&source_home),
                resolver.as_deref().map(|r| r as &dyn SecretResolver),
            )
            .ok()
            .flatten()
        });
        current
            .is_some_and(|secret| ContentDigest::of(secret.expose_secret().as_bytes()) == revision)
            && admission()
    });
    let backend = harw_provider_http::build_exact_backend_with_admission(
        &exact,
        provider_id,
        home,
        Some(&captured),
        None,
        Some(exact_admission),
    )
    .ok()?;
    Some(ChildModelRoute {
        provider: Arc::from(backend),
        provider_id: Some(ProviderId::from(provider_id)),
        model_id: Some(ModelId::from(model.id.as_str())),
        output_cap,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> ModelRequest {
        let mut history = ConversationHistory::new();
        history.push_user_text(text);
        ModelRequest::new(
            LoadedInstructions::default(),
            Vec::new(),
            history,
            Vec::new(),
        )
    }

    fn child_record(provider: &str, model: &str) -> harw_core::ChildRecord {
        let now = jiff::Timestamp::now();
        harw_core::ChildRecord {
            child: harw_types::SessionId::new(),
            parent: harw_types::SessionId::new(),
            handoff_call_id: harw_types::ToolCallId::from_str("call"),
            role: "executor".to_owned(),
            parent_role: None,
            depth: 1,
            admitted_at: now,
            lease_expires_at: now,
            budget: harw_core::AgentBudget::default(),
            allow_pause: false,
            depth_ceiling: 3,
            trace: None,
            status: harw_core::child_controller::ChildStatus::Running,
            task_complexity: None,
            model: Some(model.to_owned()),
            provider: Some(provider.to_owned()),
            consumed: harw_core::child_controller::ChildUsage::default(),
            charged_to_parent: harw_core::child_controller::ChildUsage::default(),
            live: harw_core::child_controller::ChildLiveStats {
                usage: TokenUsage::default(),
                tool_calls: 0,
            },
        }
    }

    #[test]
    fn an_exported_worker_uses_the_model_of_its_own_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        // Both providers offer `m`, but only one entry survives in `models`.
        let export = |survivor: &str,
                      reasoning: bool,
                      provider: &str,
                      model: &str|
         -> Result<_, Box<dyn std::error::Error>> {
            let mut config = harw_config::ResolvedConfig::default();
            config.env_layer.insert(
                "HARW_TEST_WORKER_PAIR_TOKEN".to_owned(),
                "fixture".to_owned(),
            );
            for (name, max_tokens) in [("a", 1000), ("b", 2000)] {
                config.providers.insert(
                    name.to_owned(),
                    toml::from_str(&format!(
                        "name = \"{name}\"\napi = \"openai-chat\"\n\
                         base_url = \"https://{name}.example/v1\"\n\
                         auth = \"env:HARW_TEST_WORKER_PAIR_TOKEN\"\n"
                    ))?,
                );
                let entry: harw_config::ModelToml = toml::from_str(&format!(
                    "id = \"m\"\nprovider = \"{name}\"\nmax_tokens = {max_tokens}\n\
                     reasoning = {}\n",
                    reasoning && name == "b"
                ))?;
                if name == survivor {
                    config.models.insert("m".to_owned(), entry.clone());
                }
                config.model_index.insert(
                    harw_config::ModelRef::new(name, "m"),
                    harw_config::ModelEntry {
                        effective: entry.clone(),
                        reported: entry,
                        own_fields: std::collections::BTreeSet::new(),
                        file: None,
                    },
                );
            }
            Ok(configured_export(
                &std::sync::Arc::new(config),
                home.path(),
                None,
                &child_record(provider, model),
                std::sync::Arc::new(|| true),
            )
            .map(|route| {
                (
                    route.provider_id.map(|id| id.as_str().to_owned()),
                    route.model_id.map(|id| id.as_str().to_owned()),
                    route.output_cap,
                )
            }))
        };
        let route = |provider: &str, cap| Some((Some(provider.to_owned()), Some("m".into()), cap));
        for survivor in ["a", "b"] {
            assert_eq!(export(survivor, false, "a", "m")?, route("a", 1000));
            assert_eq!(export(survivor, false, "b", "m")?, route("b", 2000));
            assert_eq!(export(survivor, false, "c", "m")?, None);
            assert_eq!(export(survivor, false, "a", "unknown")?, None);
            assert_eq!(export(survivor, true, "a", "m")?, route("a", 1000));
            assert_eq!(export(survivor, true, "b", "m")?, None);
        }
        Ok(())
    }

    #[test]
    fn text_request_admits_only_one_ordered_effect_per_number() -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(4_096)?;
        let first = meter.admit(1, prompt.clone())?;
        assert!(first.max_output_tokens.is_some_and(|tokens| tokens < 4_096));
        assert_eq!(
            meter.admit(1, prompt.clone()).unwrap_err(),
            WorkerProviderError::Sequence
        );
        assert_eq!(
            meter.admit(3, prompt).unwrap_err(),
            WorkerProviderError::Sequence
        );
        Ok(())
    }

    #[test]
    fn wire_rejects_route_selectors_and_non_text_history() {
        let selector = r#"{"system":"","fragments":[],"messages":[{"role":"user","text":"fixture"}],"provider":"other"}"#;
        assert!(serde_json::from_str::<WorkerPrompt>(selector).is_err());
        let mut request = request("fixture");
        request.history.push_tool_call(
            harw_types::ToolCallId::from_str("test"),
            "fs.read",
            serde_json::Value::Null,
        );
        assert!(matches!(
            WorkerPrompt::from_request(&request),
            Err(WorkerProviderError::Unsupported)
        ));
    }

    #[test]
    fn observed_usage_debits_cumulative_budget_and_unknown_cost_stops_reuse()
    -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(4_096)?.with_output_cap(128);
        let _admitted = meter.admit(1, prompt.clone())?;
        let reply = ModelResponse {
            usage: TokenUsage {
                input_tokens: 3_900,
                output_tokens: 100,
                ..TokenUsage::default()
            },
            ..ModelResponse::text("answer")
        };
        meter.complete(1, reply)?;
        assert_eq!(meter.observed_fresh_tokens(), 4_000);
        let second = meter.admit(2, prompt.clone())?;
        assert!(second.max_output_tokens.is_some_and(|tokens| tokens < 96));
        meter.complete(2, ModelResponse::text("unknown usage"))?;
        assert!(matches!(
            meter.admit(3, prompt),
            Err(WorkerProviderError::Budget)
        ));
        Ok(())
    }

    #[test]
    fn small_reported_usage_does_not_refund_the_admitted_reservation()
    -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(4_096)?;
        let admitted = meter.admit(1, prompt.clone())?;
        assert!(admitted.max_output_tokens.is_some());
        meter.complete(
            1,
            ModelResponse {
                usage: TokenUsage {
                    output_tokens: 1,
                    ..TokenUsage::default()
                },
                ..ModelResponse::text("answer")
            },
        )?;
        assert!(matches!(
            meter.admit(2, prompt),
            Err(WorkerProviderError::Budget)
        ));
        Ok(())
    }

    #[test]
    fn budget_exhaustion_cannot_authorize_provider_dispatch() -> Result<(), WorkerProviderError> {
        let prompt = WorkerPrompt::from_request(&request("fixture text"))?;
        let mut meter = WorkerModelMeter::new(1)?;
        assert_eq!(
            meter.admit(1, prompt).unwrap_err(),
            WorkerProviderError::Budget
        );
        Ok(())
    }
}
