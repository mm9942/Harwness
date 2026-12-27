//! Bound the configured provider call itself. Tokens are observed here,
//! independently of the SDK report supplied to the handoff interface.
use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use harw_agent_dsl::ir_v2::Models;
use harw_config::{ModelToml, ProviderToml, ResolvedConfig, SecretRef};
use harw_core::{
    ModelError, ModelFuture, ModelProvider, ModelRequest, ModelResponse,
    context_budget::{TokenCalibration, estimate_request_tokens},
    model::StopReason,
};
use harw_protocol::{ContentPart, TurnItem};
use harw_provider_http::{ExactRequestAdmission, build_exact_backend_with_admission};
use harw_types::{ContentDigest, ModelId, ProviderId, SessionId};

use super::{EmbeddedAgent, NetworkMountEvidence};

pub(super) struct ApprovedRoute {
    provider: ProviderToml,
    model: ModelToml,
}

impl ApprovedRoute {
    pub(super) fn select(
        agent: &str,
        signed: &Models,
        provider: &ProviderToml,
        model: &ModelToml,
    ) -> Option<Self> {
        let credential = match &provider.auth {
            Some(SecretRef::Env(name)) => {
                !name.is_empty()
                    && signed.required_env.contains(name)
                    && provider.auth_header.as_deref() != Some("none")
            }
            None => {
                provider.auth_header.as_deref() == Some("none")
                    && provider.api != "anthropic-messages"
            }
            _ => false,
        };
        if signed.provider.as_ref() != Some(&provider.name)
            || signed.model.as_ref() != Some(&model.id)
            || model.provider != provider.name
            || model.id.trim().is_empty()
            || provider.name.trim().is_empty()
            || !provider.enabled
            || !credential
            || !provider.headers.is_empty()
            || provider.api_key.is_some()
            || provider.gateway_identity_headers
            || provider.allow_insecure_lan
            || model.max_tokens == Some(0)
            || (!provider.models.is_empty() && !provider.models.contains(&model.id))
            || !provider.origin_allowlist.channels.is_empty()
            || (!provider.origin_allowlist.agents.is_empty()
                && !provider
                    .origin_allowlist
                    .agents
                    .iter()
                    .any(|id| id == agent))
        {
            return None;
        }
        provider.validate().ok()?;
        model.validate().ok()?;
        ExactRequestAdmission::effective_endpoint(provider).ok()?;
        Some(Self {
            provider: provider.clone(),
            model: model.clone(),
        })
    }

    fn install(&self, config: &mut ResolvedConfig) -> Option<()> {
        if config.harness.default_provider.as_ref() != Some(&self.provider.name)
            || config.harness.default_model.as_ref() != Some(&self.model.id)
            || !config.providers.is_empty()
            || !config.models.is_empty()
            || !config.model_index.is_empty()
        {
            return None;
        }
        config
            .providers
            .insert(self.provider.name.clone(), self.provider.clone());
        config
            .models
            .insert(self.model.id.clone(), self.model.clone());
        Some(())
    }
}

pub(super) struct Meter {
    limit: u64,
    sent: AtomicBool,
    observed: OnceLock<(ContentDigest, u64, bool)>,
    handed_off: AtomicBool,
}

impl Meter {
    pub(super) fn new(limit: u64) -> Self {
        Self {
            limit,
            sent: AtomicBool::new(false),
            observed: OnceLock::new(),
            handed_off: AtomicBool::new(false),
        }
    }

    fn reserve(
        &self,
        request: &mut ModelRequest,
        task: ContentDigest,
        ceiling: u64,
    ) -> Option<u32> {
        let [TurnItem::UserMessage(message)] = request.history.items() else {
            return None;
        };
        let [ContentPart::Text { text }] = message.content.as_slice() else {
            return None;
        };
        if !request.tools.is_empty()
            || !message.files.is_empty()
            || !message.file_context.is_empty()
            || ContentDigest::of(text.as_bytes()) != task
            || request
                .cancel
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        {
            return None;
        }
        // The same conservative input allowance as the local worker
        // provider. Actual usage is still required before settlement.
        let input = estimate_request_tokens(request, &TokenCalibration::with_bytes_per_token(1.0));
        let remaining = ceiling.min(self.limit).checked_sub(input)?;
        let cap =
            u32::try_from(remaining.min(u64::from(request.max_output_tokens.unwrap_or(u32::MAX))))
                .ok()?;
        if cap == 0 || self.sent.swap(true, Ordering::AcqRel) {
            return None;
        }
        request.max_output_tokens = Some(cap);
        request.stream = None;
        request.identity = None;
        Some(cap)
    }

    fn settle(&self, response: &ModelResponse, cap: u32, ceiling: u64) -> Option<()> {
        let usage = &response.usage;
        let input = usage.prompt_tokens();
        let total = input.checked_add(usage.output_tokens)?;
        if !self.sent.load(Ordering::Acquire)
            || input == 0
            || usage.output_tokens == 0
            || usage.output_tokens > u64::from(cap)
            || total > ceiling.min(self.limit)
            || !response.tool_calls.is_empty()
        {
            return None;
        }
        let text = response.message.as_ref()?;
        let complete = !text.trim().is_empty()
            && matches!(
                response.stop,
                StopReason::EndTurn | StopReason::StopSequence
            );
        self.observed
            .set((ContentDigest::of(text.as_bytes()), total, complete))
            .ok()
    }

    pub(super) fn take(&self, text: &str, tokens: u64, completed: bool) -> bool {
        self.observed
            .get()
            .is_some_and(|(digest, actual, complete)| {
                *digest == ContentDigest::of(text.as_bytes())
                    && *actual == tokens
                    && (!completed || *complete)
            })
            && !self.handed_off.swap(true, Ordering::AcqRel)
    }
}

struct Provider {
    evidence: NetworkMountEvidence,
    session: SessionId,
    provider: ProviderId,
    model: ModelId,
    limit: u64,
    inner: Arc<dyn ModelProvider>,
}

impl NetworkMountEvidence {
    pub(crate) fn configure(
        &self,
        agent: &EmbeddedAgent,
        config: &mut ResolvedConfig,
    ) -> Option<()> {
        let lease = self.0.upgrade()?;
        if !self.matches(agent) {
            return None;
        }
        lease.route.install(config)
    }

    pub(crate) fn provider(
        &self,
        agent: &EmbeddedAgent,
        config: &ResolvedConfig,
        limit: u64,
    ) -> Option<Arc<dyn ModelProvider>> {
        let lease = self.0.upgrade()?;
        if !self.matches(agent) || limit == 0 {
            return None;
        }
        // Never construct a routing backend for this profile. Use the same
        // one-shot HTTP path as the local worker and check the exact live
        // lease again after any provider pacing delay, before the HTTP send.
        let evidence = self.0.clone();
        let admission = ExactRequestAdmission::new(move || {
            evidence.upgrade().is_some_and(|lease| {
                lease.ready()
                    && lease.started.load(Ordering::Acquire)
                    && lease.model.sent.load(Ordering::Acquire)
                    && lease.model.observed.get().is_none()
            })
        });
        let provider = lease.route.provider.name.as_str();
        let model = lease.route.model.id.as_str();
        let mut exact = ResolvedConfig::default();
        exact.harness.default_provider = Some(provider.to_owned());
        exact.harness.default_model = Some(model.to_owned());
        lease.route.install(&mut exact)?;
        if config.harness.default_provider != exact.harness.default_provider
            || config.harness.default_model != exact.harness.default_model
        {
            return None;
        }
        let inner = build_exact_backend_with_admission(
            &exact,
            provider,
            &lease.sandbox,
            None,
            None,
            Some(admission),
        )
        .ok()?;
        Some(Arc::new(Provider {
            evidence: self.clone(),
            session: lease.session.clone(),
            provider: ProviderId::from(provider),
            model: ModelId::from(model),
            limit: limit.min(lease.model.limit),
            inner: Arc::from(inner),
        }))
    }
}

fn rejected() -> ModelError {
    ModelError::RequestFailed("native worker grant or usage unavailable".to_owned())
}

impl ModelProvider for Provider {
    fn respond<'a>(&'a self, mut request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let lease = self.evidence.0.upgrade().ok_or_else(rejected)?;
            if !lease.ready()
                || !lease.started.load(Ordering::Acquire)
                || request
                    .provider_id
                    .as_ref()
                    .is_some_and(|id| id != &self.provider)
                || request
                    .model_id
                    .as_ref()
                    .is_some_and(|id| id != &self.model)
                || request.identity.as_ref().is_none_or(|id| {
                    id.session != self.session.as_str()
                        || id.agent != self.session.as_str()
                        || id.role != "worker"
                })
            {
                return Err(rejected());
            }
            request.provider_id = Some(self.provider.clone());
            request.model_id = Some(self.model.clone());
            let cap = lease
                .model
                .reserve(&mut request, lease.task, self.limit)
                .ok_or_else(rejected)?;
            lease.confirm_effect().await.ok_or_else(rejected)?;
            let response = tokio::select! {
                biased;
                () = lease.stop.cancelled() => return Err(rejected()),
                result = self.inner.respond(request) => result?,
            };
            if !lease.ready() {
                return Err(rejected());
            }
            lease
                .model
                .settle(&response, cap, self.limit)
                .ok_or_else(rejected)?;
            Ok(response)
        })
    }

    fn pinned_model_id(&self) -> Option<String> {
        Some(self.model.as_str().to_owned())
    }
    fn pinned_provider_id(&self) -> Option<String> {
        Some(self.provider.as_str().to_owned())
    }
    fn pacing_wait(&self) -> Option<Duration> {
        self.inner.pacing_wait()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_core::ConversationHistory;
    use harw_extension_api::LoadedInstructions;

    #[test]
    fn operator_route_must_match_the_signed_model_and_credential_reference()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut provider: ProviderToml = toml::from_str(
            r#"
            name = "approved"
            api = "openai-responses"
            base_url = "https://provider.example/v1"
            auth = "env:WORKER_TOKEN"
        "#,
        )?;
        let model: ModelToml = toml::from_str(
            r#"
            id = "exact"
            provider = "approved"
        "#,
        )?;
        let mut signed = Models {
            provider: Some("approved".into()),
            model: Some("exact".into()),
            ..Models::default()
        };
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_none());
        signed.required_env.push("WORKER_TOKEN".into());
        let route =
            ApprovedRoute::select("agent", &signed, &provider, &model).ok_or("selection")?;
        let mut config = ResolvedConfig::default();
        config.harness.default_model.clone_from(&signed.model);
        config.harness.default_provider.clone_from(&signed.provider);
        route.install(&mut config).ok_or("configuration")?;
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.models.len(), 1);
        assert!(route.install(&mut config).is_none());
        // A leftover index entry would shadow the signed model.
        config.providers.clear();
        config.models.clear();
        config.model_index.insert(
            harw_config::ModelRef::new("approved", "exact"),
            harw_config::ModelEntry {
                effective: model.clone(),
                reported: model.clone(),
                own_fields: std::collections::BTreeSet::new(),
                file: None,
            },
        );
        assert!(route.install(&mut config).is_none());
        signed.model = Some("different".into());
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_none());
        signed.model = Some("exact".into());
        provider.origin_allowlist.agents.push("other".into());
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_none());
        Ok(())
    }

    #[test]
    fn a_credential_file_is_no_worker_credential() -> Result<(), Box<dyn std::error::Error>> {
        let mut provider: ProviderToml = toml::from_str(
            r#"
            name = "approved"
            api = "openai-responses"
            base_url = "https://provider.example/v1"
            auth = "file:/work/harw-worker/provider.token"
        "#,
        )?;
        let model: ModelToml = toml::from_str("id = \"exact\"\nprovider = \"approved\"")?;
        let signed = Models {
            provider: Some("approved".into()),
            model: Some("exact".into()),
            ..Models::default()
        };
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_none());
        // An endpoint without any credential remains the only alternative to
        // the signed environment variable.
        provider.auth = None;
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_none());
        provider.auth_header = Some("none".into());
        assert!(ApprovedRoute::select("agent", &signed, &provider, &model).is_some());
        Ok(())
    }

    fn request() -> ModelRequest {
        let mut history = ConversationHistory::new();
        history.push_user_text("approved");
        ModelRequest::new(
            LoadedInstructions {
                system_prompt: "Review".into(),
                fragments: vec![],
            },
            vec![],
            history,
            vec![],
        )
    }

    #[test]
    fn exact_prompt_and_remaining_budget_are_checked_before_the_only_dispatch() {
        let mut request = request();
        let input = estimate_request_tokens(&request, &TokenCalibration::with_bytes_per_token(1.0));
        let task = ContentDigest::of(b"approved");
        let meter = Meter::new(input + 7);
        assert!(
            meter
                .reserve(&mut request, ContentDigest::of(b"other"), u64::MAX)
                .is_none()
        );
        assert!(meter.reserve(&mut request, task, input).is_none());
        assert_eq!(meter.reserve(&mut request, task, input + 5), Some(5));
        assert_eq!(request.max_output_tokens, Some(5));
        assert!(meter.reserve(&mut request, task, u64::MAX).is_none());
        let mut request = self::request();
        request.history.push_user_text("approved");
        assert!(
            Meter::new(u64::MAX)
                .reserve(&mut request, task, u64::MAX)
                .is_none()
        );
    }

    #[test]
    fn no_missing_usage_overrun_or_substitution_can_settle_the_handoff() -> Result<(), &'static str>
    {
        let meter = Meter::new(8192);
        let mut request = request().with_max_output_tokens(Some(4));
        let cap = meter
            .reserve(&mut request, ContentDigest::of(b"approved"), 8192)
            .ok_or("dispatch")?;
        assert_eq!(cap, 4);
        let mut response = ModelResponse::text("answer");
        assert!(meter.settle(&response, cap, 8192).is_none());
        response.usage.input_tokens = 40;
        response.usage.output_tokens = 5;
        assert!(meter.settle(&response, cap, 8192).is_none());
        response.usage.output_tokens = 4;
        response.usage.cache_separate = true;
        response.usage.cached_tokens = Some(8);
        assert!(meter.settle(&response, cap, 51).is_none());
        meter.settle(&response, cap, 8192).ok_or("usage")?;
        assert!(!meter.take("different", 52, true));
        assert!(!meter.take("answer", 44, true));
        assert!(meter.take("answer", 52, true));
        assert!(!meter.take("answer", 52, true));
        Ok(())
    }
}
