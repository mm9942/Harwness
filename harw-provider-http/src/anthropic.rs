//! Nativer Anthropic-Messages-Transport (Claude-nativ) — alternativer Weg zum
//! OpenAI-kompatiblen Pfad.
//!
//! ## Verantwortung
//! Diese Datei besitzt die konkrete, netzwerkgestützte Umsetzung des
//! Anthropic-`/v1/messages`-Schemas für Claude-Modelle. Derselbe Transport
//! bedient **drei Ziele**, die sich nur in Endpoint-URL und Auth-Header
//! unterscheiden:
//! 1. Anthropic-direkt mit API-Key (`x-api-key`).
//! 2. Anthropic-direkt mit OAuth-/Setup-Token (`Authorization: Bearer` +
//!    `anthropic-beta: oauth-2025-04-20`).
//! 3. Azure-AI-Foundry-Gateway zu Claude mit `x-api-key`.
//!
//! Es ist der **native** Weg (echtes Messages-Wire-Schema), nicht der
//! OpenAI-Chat-Shim.
//!
//! ## Nebenläufigkeit
//! [`AnthropicMessagesProvider`] ist `Send + Sync` (`reqwest::Client` teilt
//! sich intern und klont günstig). `respond` liefert ein `Box::pin`-Future.
//! `build_named_provider` (in `lib.rs`) installiert über
//! [`AnthropicMessagesProvider::configure_concurrency`] denselben
//! [`crate::DynamicConcurrencyLimiter`] wie der OpenAI-kompatible Pfad —
//! ein Permit pro Request, gehalten bis der Response-Body vollständig
//! gelesen ist — sowie über [`AnthropicMessagesProvider::configure_rate_limit`]
//! denselben [`crate::rate_limiter::ProviderRateLimiter`] (Header-Pacing plus
//! HTTP-429-Zähler via `record_rate_limited`). Beide sind über
//! `impl `[`crate::ProviderLoadControl`]` for AnthropicMessagesProvider`
//! beobacht- und live verstellbar (Anthropic-Parität zu
//! [`crate::OpenAiResponsesProvider`], W6b).
//!
//! ## Sicherheit
//! Das Credential liegt in `secrecy::SecretString` und wird ausschließlich beim
//! Setzen des Auth-Headers via `ExposeSecret` offengelegt — niemals geloggt.

use crate::tool_names::ToolNameCodec;
use harw_core::model::StopReason;
use harw_core::{
    ModelError, ModelFuture, ModelProvider, ModelRequest, ModelResponse, ToolCallResult,
};
use harw_protocol::OpaqueReasoning;
use harw_tools::discovery::{RESIDENT_TOOL_NAMES, TOOL_DISCOVER_NAME};
use harw_tools::spec::TOOL_DESCRIBE_NAME;
use harw_tools::{FunctionToolSpec, JsonSchema, JsonSchemaType, ToolCall, ToolName, ToolSpec};
use harw_types::{TokenUsage, ToolCallId};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

const INVALID_CUSTOM_HEADERS_ERROR: &str = "invalid ANTHROPIC_CUSTOM_HEADERS configuration";

/// Pflicht-Version des Anthropic-Wire-Protokolls.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Beta-Header, der für OAuth-/Setup-Token-Auth gegen `/v1/messages` nötig ist.
pub const ANTHROPIC_OAUTH_BETA: &str = "oauth-2025-04-20";
/// Beta-Header für `thinking.block_binding` (siehe [`configure_thinking_binding`]).
const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";
/// Standard-Basis eines direkten Anthropic-Providers.
pub const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
/// Offizieller Host der Anthropic-API (Host von [`DEFAULT_ANTHROPIC_BASE_URL`]).
/// Nur an diesen Host gehen implizite Umgebungs-Credentials
/// (`CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_API_KEY`).
pub(crate) const ANTHROPIC_API_HOST: &str = "api.anthropic.com";
/// Default-Ausgabe-Token-Obergrenze, falls die Anfrage keine vorgibt
/// (`ModelRequest::max_output_tokens == None`). Wird wie ein explizit
/// angeforderter Wert über `anthropic_caps::clamp_max_tokens` auf das
/// Ausgabe-Limit des Modells geklemmt.
pub const DEFAULT_MAX_TOKENS: u32 = 16_384;
/// Byte-Deckel je gerendertem Tool-Ergebnis im Messages-Body, wenn der
/// Request keinen setzt (`ModelRequest::tool_result_max_bytes == None`).
pub const DEFAULT_TOOL_RESULT_MAX_BYTES: usize = 64 * 1024;
/// Höchstgröße einer nachgeladenen Tool-Definition als JSON.
const MAX_LOADED_DEFINITION_BYTES: usize = 64 * 1024;
/// Höchstzahl und Gesamtgröße der Definitionen, die allein wegen ihres
/// Discovery-Ergebnisses im Verlauf nachgeladen bleiben.
const MAX_LOADED_DEFINITIONS: usize = 64;
const MAX_LOADED_DEFINITIONS_BYTES: usize = 256 * 1024;
/// Anfang des Platzhalters, den harw-core beim Kappen in die Mitte eines
/// Tool-Ergebnisses setzt (`truncated_placeholder` in `harw-core/src/history.rs`).
const SHORTENED_RESULT_MARKER: &str = "[Tool-Ergebnis gekürzt: ";

/// Warnhinweis für die Nutzung eines Abo-OAuth-/Setup-Tokens (Claude Free/Pro/Max)
/// mit `harw` statt eines Console-API-Keys.
///
/// # Description
/// Laut Anthropics Nutzungsbedingungen ist Abo-OAuth für Claude Code und
/// native Anthropic-Apps vorgesehen; Drittanbieter-Tools sollen API-Keys aus
/// der Claude Console nutzen. Nach Sekundärquellen (Presse/Community, Stand
/// 2026; keine direkt verifizierbare Anthropic-Primärquelle mit Datum) hat
/// Anthropic diese Regel zwischen Januar und April 2026 stufenweise
/// **serverseitig durchgesetzt** — Drittanbieter-Harnesses wie `harw` können
/// dadurch bereits ohne Vorwarnung mit Ablehnungen/Rate-Limits statt nur
/// einer ToS-Warnung konfrontiert sein. Diese Konstante beschreibt den
/// berichteten Durchsetzungsstand so vorsichtig wie die Beleglage es
/// zulässt, nicht als bestätigte Tatsache.
///
/// Quellen: <https://code.claude.com/docs/en/legal-and-compliance>,
/// <https://platform.claude.com/docs/en/api/rate-limits>,
/// <https://dev.to/mcrolly/anthropic-kills-claude-subscription-access-for-third-party-tools-like-openclaw-what-it-means-for-3ipc>,
/// <https://gigazine.net/gsc_news/en/20260220-anthropic-third-party-block/>,
/// <https://www.sovereignmagazine.com/article/anthropic-blocks-openclaw-claude-subscriptions>,
/// <https://geol.ai/briefing/anthropic-blocks-thirdparty-agent-harnesses-for-claude-subscriptions-apr-4-2026-what-it-changes-for>
pub const ANTHROPIC_SUBSCRIPTION_TOKEN_WARNING: &str = "Hinweis: Du nutzt ein Abo-OAuth-/Setup-Token (Claude Free/Pro/Max) statt eines API-Keys. \
Laut Anthropics Nutzungsbedingungen ist Abo-OAuth für Claude Code und native Anthropic-Apps vorgesehen; \
Drittanbieter-Tools sollen API-Keys aus der Claude Console nutzen. \
Nach mehreren Presse-/Community-Berichten (Stand 2026, keine bestätigte Anthropic-Primärquelle mit Datum) \
setzt Anthropic diese Regel seit Anfang 2026 stufenweise serverseitig durch – \
Drittanbieter-Tools wie harw können daher schon jetzt ohne Vorwarnung abgelehnt oder limitiert werden, \
nicht erst durch eine künftige Änderung. \
Nutzung auf eigene Gefahr. Stabil: API-Key (platform.claude.com). \
Quellen: https://code.claude.com/docs/en/legal-and-compliance, https://platform.claude.com/docs/en/api/rate-limits";

/// Art des Anthropic-Credentials und damit des Auth-Header-Schemas.
///
/// # Description
/// - [`AnthropicCredential::ApiKey`] → Header `x-api-key` (Anthropic-API-Key
///   **oder** Foundry-Deployment-Key).
/// - [`AnthropicCredential::OAuth`] → Header `Authorization: Bearer` **plus**
///   `anthropic-beta: oauth-2025-04-20` (Setup-Token / OAuth).
#[derive(Clone)]
pub enum AnthropicCredential {
    /// Statischer API-Key (Anthropic oder Foundry). Header `x-api-key`.
    ApiKey(SecretString),
    /// OAuth-/Setup-Token. Header `Authorization: Bearer` + oauth-beta.
    OAuth(SecretString),
    /// Microsoft Entra bearer token, without Anthropic OAuth beta headers.
    Bearer(SecretString),
}

/// HTTP-Provider gegen die native Anthropic-Messages-API.
///
/// # Description
/// Hält den geteilten `reqwest::Client`, die **vollständige** Endpoint-URL
/// (`…/v1/messages`), den Modellnamen und das geheime Credential.
/// Implementiert [`harw_core::ModelProvider`].
///
/// # Concurrency
/// `Send + Sync`; hinter einem `Arc` von mehreren Threads nutzbar.
pub struct AnthropicMessagesProvider {
    client: reqwest::Client,
    exact_admission: Option<crate::ExactRequestAdmission>,
    /// Vollständige Endpoint-URL, z. B. `https://api.anthropic.com/v1/messages`
    /// oder `https://<res>.services.ai.azure.com/anthropic/v1/messages`.
    messages_url: String,
    provider_id: String,
    model: String,
    credential: AnthropicCredential,
    max_tokens: u32,
    request_timeout: Duration,
    /// Runde 7, Teil L4: Leerlauf-Zeitlimit gestreamter Antworten (siehe
    /// [`Self::configure_timeouts`]).
    stream_idle_timeout: Duration,
    configured_headers: Option<reqwest::header::HeaderMap>,
    /// Client-seitiger Rate-Limiter (siehe
    /// [`crate::rate_limiter::ProviderRateLimiter`]); standardmäßig
    /// deaktiviert (`ProviderRateLimiter::new(None)`) — dieser Konstruktionsweg
    /// hat keinen Zugriff auf `harw_config::ProviderToml::rate_limit`.
    rate_limiter: std::sync::Arc<crate::rate_limiter::ProviderRateLimiter>,
    /// Harte, zur Laufzeit elastisch verstellbare Nebenläufigkeitsgrenze
    /// (siehe [`harw_config::ProviderToml::max_concurrency`] und
    /// [`crate::DynamicConcurrencyLimiter`]); `None` nur bei [`Self::new`]/
    /// [`Self::from_base`] (kein Limiter installiert). `build_named_provider`
    /// installiert über [`Self::configure_concurrency`] immer einen Limiter
    /// — auch für `max_concurrency: None` (unbegrenzt) — damit ein späterer
    /// Ops-Layer per [`crate::DynamicConcurrencyLimiter::set_target`] auch
    /// ursprünglich unbegrenzte Provider nachträglich deckeln kann. Anders
    /// als `rate_limiter` (reaktives Header-Pacing) blockiert dies
    /// zusätzliche Requests rein client-seitig, bevor sie überhaupt gesendet
    /// werden.
    concurrency_limiter: Option<Arc<crate::DynamicConcurrencyLimiter>>,
    /// `auth.credential_pool[provider_id]`, falls nicht-leer konfiguriert
    /// (siehe `crate::credential_pool`-Moduldoku „Credential-Pool"). `None`
    /// heißt: dieser Provider nutzt ausschließlich `credential`/`messages_url`
    /// oben (unverändertes Verhalten ohne Pool).
    credential_pool: Option<Arc<crate::credential_pool::CredentialPool<AnthropicCredential>>>,
    /// Pro-Modell-Entscheidung für SSE-Streaming (siehe [`crate::sse::StreamPolicy`]).
    stream_policy: crate::sse::StreamPolicy,
    /// Client-seitige RPM/TPM-Budgets (siehe [`crate::budget`]); leer (ohne
    /// Wirkung) bis `build_named_provider` sie über
    /// [`Self::configure_budgets`] setzt.
    budgets: crate::budget::ProviderBudgets,
    /// Exact, identity-bound native assistant rounds; never exposed in logs.
    thinking_replay: crate::anthropic_replay::AnthropicReplayCache,
    /// Modelle mit `[capabilities] reasoning_replay = "strict"` (siehe
    /// [`crate::replay_bounds`]); alle übrigen degradieren.
    strict_replay_models: std::collections::BTreeSet<String>,
}

impl AnthropicMessagesProvider {
    pub(crate) fn force_single_dispatch(
        &mut self,
        admission: Option<crate::ExactRequestAdmission>,
    ) -> crate::HttpProviderResult<()> {
        self.client = super::one_shot_http_client(&self.messages_url)?;
        self.exact_admission = admission;
        self.credential_pool = None;
        Ok(())
    }

    /// Baut einen Provider aus einer bereits zusammengesetzten Endpoint-URL.
    ///
    /// # Arguments
    /// - `messages_url` (`impl Into<String>`): vollständige `/v1/messages`-URL.
    /// - `model` (`impl Into<String>`): Modell-/Deployment-Name für `model`.
    /// - `credential` ([`AnthropicCredential`]): bestimmt das Auth-Header-Schema.
    ///
    /// # Returns
    /// Einen einsatzbereiten [`AnthropicMessagesProvider`] mit
    /// [`DEFAULT_MAX_TOKENS`].
    ///
    /// # Errors
    /// [`super::HttpProviderError::ClientBuild`] aus [`super::http_client_for_endpoint`],
    /// wenn der geteilte `reqwest::Client` nicht gebaut werden kann.
    pub fn new(
        messages_url: impl Into<String>,
        model: impl Into<String>,
        credential: AnthropicCredential,
    ) -> super::HttpProviderResult<Self> {
        let messages_url = messages_url.into();
        super::validate_endpoint(&messages_url)?;
        Self::with_validated_endpoint(messages_url, model, credential)
    }

    pub(super) fn with_validated_endpoint(
        messages_url: String,
        model: impl Into<String>,
        credential: AnthropicCredential,
    ) -> super::HttpProviderResult<Self> {
        Ok(Self {
            client: super::http_client_for_endpoint(&messages_url)?,
            exact_admission: None,
            messages_url,
            provider_id: "anthropic".to_owned(),
            model: model.into(),
            credential,
            max_tokens: DEFAULT_MAX_TOKENS,
            request_timeout: super::DEFAULT_REQUEST_TIMEOUT,
            stream_idle_timeout: super::DEFAULT_REQUEST_TIMEOUT,
            configured_headers: None,
            rate_limiter: std::sync::Arc::new(crate::rate_limiter::ProviderRateLimiter::new(None)),
            concurrency_limiter: None,
            credential_pool: None,
            stream_policy: crate::sse::StreamPolicy::default(),
            budgets: crate::budget::ProviderBudgets::default(),
            thinking_replay: crate::anthropic_replay::AnthropicReplayCache::default(),
            strict_replay_models: std::collections::BTreeSet::new(),
        })
    }

    /// Baut einen Provider aus Basis-URL + Modell + Credential.
    ///
    /// # Description
    /// Setzt die Endpoint-URL über [`anthropic_messages_url`] zusammen (inkl.
    /// Trailing-Slash- und doppel-`/v1`-Normalisierung).
    ///
    /// # Errors
    /// Siehe [`Self::new`].
    pub fn from_base(
        base_url: &str,
        model: impl Into<String>,
        credential: AnthropicCredential,
    ) -> super::HttpProviderResult<Self> {
        Self::new(anthropic_messages_url(base_url), model, credential)
    }

    pub(crate) fn configure(&mut self, id: &str, headers: reqwest::header::HeaderMap) {
        self.provider_id = id.to_owned();
        self.configured_headers = Some(headers);
    }

    /// Setzt den Rate-Limiter aus der Provider-Konfiguration
    /// (`harw_config::ProviderToml::rate_limit`); aufgerufen von
    /// `build_named_provider` im Anthropic-Zweig, da `AnthropicMessagesProvider`
    /// selbst keinen `from_named_config`-Konstruktionsweg besitzt.
    /// Setzt den Credential-Pool (siehe `crate::credential_pool`-Moduldoku
    /// „Credential-Pool"); aufgerufen von `build_named_provider` im
    /// Anthropic-Zweig, wenn `auth.credential_pool[provider_id]` nicht-leer
    /// ist. `None` lässt das Feld unverändert `None` (kein Pool, unverändertes
    /// Verhalten über `self.credential`/`self.messages_url`).
    pub(crate) fn configure_credential_pool(
        &mut self,
        pool: Option<crate::credential_pool::CredentialPool<AnthropicCredential>>,
    ) {
        self.credential_pool = pool.map(Arc::new);
    }

    pub(crate) fn configure_stream_policy(&mut self, policy: crate::sse::StreamPolicy) {
        self.stream_policy = policy;
    }

    /// Setzt die client-seitigen RPM/TPM-Budgets (siehe [`crate::budget`]);
    /// aufgerufen von `build_named_provider` im Anthropic-Zweig mit dem
    /// Ergebnis von `ProviderBudgetRegistry::configure_provider`.
    pub(crate) fn configure_budgets(&mut self, budgets: crate::budget::ProviderBudgets) {
        self.budgets = budgets;
    }

    /// Runde 7, Teil L4: Setzt Request- und Streaming-Leerlauf-Zeitlimit
    /// (aus `ProviderToml::effective_request_timeout_secs` bzw.
    /// `effective_stream_idle_timeout_secs`).
    ///
    /// # Arguments
    /// - `request_timeout`: Gesamtlimit nicht gestreamter Requests bzw.
    ///   Wartezeit bis zu den Headern gestreamter Requests.
    /// - `stream_idle_timeout`: höchste Pause zwischen zwei Stream-Chunks.
    pub(crate) fn configure_timeouts(
        &mut self,
        request_timeout: Duration,
        stream_idle_timeout: Duration,
    ) {
        self.request_timeout = request_timeout;
        self.stream_idle_timeout = stream_idle_timeout;
    }

    pub(crate) fn configure_rate_limit(&mut self, rate_limit: Option<harw_config::RateLimitToml>) {
        self.rate_limiter =
            std::sync::Arc::new(crate::rate_limiter::ProviderRateLimiter::new(rate_limit));
    }

    /// Setzt die Modelle, deren Thinking-Replay bei verlorener Kontinuität
    /// hart abbricht (`[capabilities] reasoning_replay = "strict"`).
    pub(crate) fn configure_strict_replay_models(
        &mut self,
        models: std::collections::BTreeSet<String>,
    ) {
        self.strict_replay_models = models;
    }

    /// Installiert einen [`crate::DynamicConcurrencyLimiter`] aus
    /// `harw_config::ProviderToml::max_concurrency`; aufgerufen von
    /// `build_named_provider` im Anthropic-Zweig — analog zu
    /// `OpenAiResponsesProvider::from_named_config`, das ebenfalls immer
    /// einen Limiter installiert, auch für `max_concurrency: None`
    /// (unbegrenzt), damit ein späterer Ops-Layer die Grenze nachträglich
    /// per [`crate::DynamicConcurrencyLimiter::set_target`] setzen kann.
    pub(crate) fn configure_concurrency(&mut self, max_concurrency: Option<usize>) {
        self.concurrency_limiter = Some(Arc::new(crate::DynamicConcurrencyLimiter::new(
            max_concurrency,
        )));
    }

    /// Liefert einen geteilten Zugriff auf den installierten
    /// [`crate::DynamicConcurrencyLimiter`], falls einer via
    /// [`Self::configure_concurrency`] gesetzt wurde.
    ///
    /// # Returns
    /// `Some(&Arc<DynamicConcurrencyLimiter>)`, geklont über `Arc::clone` für
    /// den Aufrufer, oder `None`, wenn dieser Provider über [`Self::new`]/
    /// [`Self::from_base`] statt `build_named_provider` gebaut wurde.
    #[must_use]
    pub fn concurrency_limiter(&self) -> Option<Arc<crate::DynamicConcurrencyLimiter>> {
        self.concurrency_limiter.as_ref().map(Arc::clone)
    }

    /// Liefert einen geteilten Zugriff auf den
    /// [`crate::rate_limiter::ProviderRateLimiter`] dieses Providers.
    ///
    /// # Returns
    /// Ein geklonter `Arc<ProviderRateLimiter>` (immer vorhanden — jeder
    /// Provider hat einen Rate-Limiter, ggf. nur deaktiviert).
    #[must_use]
    pub fn rate_limiter_handle(&self) -> Arc<crate::rate_limiter::ProviderRateLimiter> {
        Arc::clone(&self.rate_limiter)
    }

    /// Momentaufnahme von Nebenläufigkeits-/Rate-Limit-Zustand dieses
    /// Providers. Siehe [`crate::ProviderLoadStatus`]. Identisch zu
    /// `<Self as crate::ProviderLoadControl>::provider_status`; als eigene
    /// Methode nutzbar, ohne den Trait zu importieren.
    #[must_use]
    pub fn load_status(&self) -> crate::ProviderLoadStatus {
        crate::provider_load_status(
            &self.provider_id,
            self.concurrency_limiter.as_deref(),
            &self.rate_limiter,
        )
        .with_budgets(&self.budgets)
    }

    /// Resolves the model for one request after checking its provider affinity.
    ///
    /// A request without a provider ID (or with an empty one) remains compatible
    /// with the configured provider. A non-empty provider ID must match exactly;
    /// otherwise this provider must not route the request. Likewise, an absent or
    /// empty model ID retains the configured model default.
    fn selected_model<'a>(&'a self, request: &'a ModelRequest) -> Result<&'a str, ModelError> {
        if let Some(provider_id) = request.provider_id.as_ref()
            && !provider_id.as_str().is_empty()
            && provider_id.as_str() != self.provider_id.as_str()
        {
            return Err(ModelError::RequestFailed(format!(
                "request targets provider '{}' but this HTTP provider is configured for '{}'",
                provider_id, self.provider_id
            )));
        }

        Ok(request
            .model_id
            .as_ref()
            .filter(|model_id| !model_id.as_str().is_empty())
            .map_or(self.model.as_str(), |model_id| model_id.as_str()))
    }

    /// Liefert Credential + vollständige `/v1/messages`-URL für einen Versuch.
    ///
    /// # Description
    /// `credential_idx` wählt (falls `Some` und [`Self::credential_pool`]
    /// gesetzt) einen konkreten Pool-Eintrag; dessen `base_url`-Override
    /// wird über [`anthropic_messages_url`] zur vollständigen Endpoint-URL
    /// normalisiert, wenn gesetzt, sonst bleibt `self.messages_url` die
    /// URL. Ohne Pool oder mit `credential_idx: None` liefert dies
    /// unverändert `self.credential`/`self.messages_url` — das bisherige
    /// Verhalten ohne Credential-Pool.
    fn request_target(&self, credential_idx: Option<usize>) -> (&AnthropicCredential, String) {
        match (credential_idx, &self.credential_pool) {
            (Some(index), Some(pool)) => {
                let entry = pool.entry(index);
                let url = match &entry.base_url {
                    Some(base) => anthropic_messages_url(base),
                    None => self.messages_url.clone(),
                };
                (&entry.value, url)
            }
            _ => (&self.credential, self.messages_url.clone()),
        }
    }
}

/// Setzt aus einer Basis-URL die vollständige `/v1/messages`-Endpoint-URL
/// zusammen.
///
/// # Description
/// Normalisiert die Eingabe robust gegen die zwei realen Formen:
/// - Foundry: `https://<res>.services.ai.azure.com/anthropic/` (Trailing-Slash)
/// - Anthropic-Katalog: `https://api.anthropic.com/v1` (bereits `/v1`)
///
/// Trailing-`/` werden entfernt; ein bereits vorhandenes `/v1`-Suffix wird
/// abgeschnitten, bevor `/v1/messages` angehängt wird — so entsteht nie
/// `//v1/messages` oder `/v1/v1/messages`.
///
/// # Examples
/// ```
/// use harw_provider_http::anthropic_messages_url;
/// assert_eq!(
///     anthropic_messages_url("https://x.services.ai.azure.com/anthropic/"),
///     "https://x.services.ai.azure.com/anthropic/v1/messages"
/// );
/// assert_eq!(
///     anthropic_messages_url("https://api.anthropic.com/v1"),
///     "https://api.anthropic.com/v1/messages"
/// );
/// ```
#[must_use]
pub fn anthropic_messages_url(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let root = root.trim_end_matches('/');
    format!("{root}/v1/messages")
}

/// Parses the optional custom-header environment variable without accepting
/// malformed or control-character-containing header data.
fn parse_anthropic_custom_headers(
    raw: &str,
) -> Result<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>, ModelError> {
    let mut headers = Vec::new();
    for header_spec in raw.split(',') {
        let header_spec = header_spec.trim();
        let Some((name, value)) = header_spec.split_once(':') else {
            return Err(ModelError::RequestFailed(
                INVALID_CUSTOM_HEADERS_ERROR.to_owned(),
            ));
        };
        let name = name.trim();
        let value = value.trim();
        if name.is_empty() || value.contains('\r') || value.contains('\n') {
            return Err(ModelError::RequestFailed(
                INVALID_CUSTOM_HEADERS_ERROR.to_owned(),
            ));
        }
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ModelError::RequestFailed(INVALID_CUSTOM_HEADERS_ERROR.to_owned()))?;
        if super::transport_header(&name) {
            return Err(ModelError::RequestFailed(
                INVALID_CUSTOM_HEADERS_ERROR.to_owned(),
            ));
        }
        let mut value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| ModelError::RequestFailed(INVALID_CUSTOM_HEADERS_ERROR.to_owned()))?;
        value.set_sensitive(true);
        headers.push((name, value));
    }
    Ok(headers)
}

fn anthropic_custom_headers()
-> Result<Option<Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>>, ModelError> {
    match std::env::var("ANTHROPIC_CUSTOM_HEADERS") {
        Ok(raw) if raw.trim().is_empty() => Ok(None),
        Ok(raw) => parse_anthropic_custom_headers(&raw).map(Some),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ModelError::RequestFailed(
            INVALID_CUSTOM_HEADERS_ERROR.to_owned(),
        )),
    }
}

/// Übersetzt die dem Modell angebotenen [`ToolSpec`]s in das Anthropic-
/// Wire-Format des `tools`-Arrays: `{name, description, input_schema}`.
///
/// # Description
/// Aktuell existiert nur `ToolSpec::Function`; die `input_schema` ist die
/// JSON-Schema-Repräsentation der Tool-Parameter ([`harw_tools::JsonSchema`]
/// via `serde_json::to_value`). Ein Serialisierungsfehler ist praktisch
/// ausgeschlossen (reine Daten-Struktur ohne fehlbare Typen) — im
/// unwahrscheinlichen Fehlerfall wird ein leeres Objekt-Schema verwendet,
/// statt zu paniken.
///
/// Tools aus `deferred` (interne Namen) stehen hinter allen übrigen und tragen
/// `"defer_loading": true`: Die API hält sie aus dem Präfix heraus, sodass ein
/// weiteres nachgeladenes Tool den Prompt-Cache nicht verwirft. Beide Gruppen
/// behalten die Reihenfolge von `tools`.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool>
fn build_anthropic_tools(
    tools: &[ToolSpec],
    names: &ToolNameCodec,
    deferred: &BTreeSet<String>,
) -> Vec<Value> {
    let (loaded, offered): (Vec<&ToolSpec>, Vec<&ToolSpec>) = tools
        .iter()
        .partition(|spec| deferred.contains(spec.name()));
    offered
        .into_iter()
        .chain(loaded)
        .map(|spec| match spec {
            ToolSpec::Function(f) => {
                let input_schema =
                    serde_json::to_value(&f.parameters).unwrap_or_else(|_| serde_json::json!({}));
                let mut tool = serde_json::json!({
                    "name": names.encode(f.name.as_str()),
                    "description": f.description,
                    "input_schema": input_schema,
                });
                if deferred.contains(f.name.as_str()) {
                    tool["defer_loading"] = Value::Bool(true);
                }
                tool
            }
        })
        .collect()
}

/// `true`, wenn Modell und Endpoint `defer_loading` und `tool_reference`
/// nachweislich annehmen.
///
/// # Description
/// Jede Zeile der Capability-Tabelle ist Claude 4.5 oder neuer.
/// `has_preserved_thinking` ergänzt Schreibweisen mit Anbieter-Präfix; gerade
/// diese Modelle können ein geändertes Präfix mit HTTP 400 beantworten. Nur vom
/// offiziellen Host ist die Unterstützung sicher: Foundry-Deployments,
/// Gateways und lokale Endpoints behalten den bisherigen Body, zumal auch die
/// Absicherung in [`configure_thinking_binding`] nur dort greift. Ohne diese
/// Unterstützung läuft [`load_discovered_tools`] nicht, es gelangt also auch
/// keine Definition aus dem Verlauf in den Request.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool>
fn supports_deferred_tools(model: &str, endpoint: &str) -> bool {
    super::endpoint_is_official_host(endpoint, ANTHROPIC_API_HOST)
        && (crate::anthropic_caps::lookup(model).is_some()
            || crate::anthropic_caps::has_preserved_thinking(model))
}

/// Nachgeladene Tools eines Requests, ermittelt von [`load_discovered_tools`].
#[derive(Default)]
struct Discovery {
    /// Je Discovery-Ergebnis, das mindestens ein zurückgestelltes Tool nennt.
    /// Schlüssel ist der Index in `history.to_model_messages()`, weil Call-IDs
    /// anderer Provider mehrfach vorkommen können.
    results: BTreeMap<usize, DiscoveredTools>,
    /// Interne Namen aller Tools, die `defer_loading` tragen.
    deferred: BTreeSet<String>,
}

/// Gekürzter Text eines Discovery-Ergebnisses.
struct ShortenedResult<'a> {
    /// Index in `history.to_model_messages()`.
    index: usize,
    text: String,
    /// Bei `tool.describe` der erfragte Name.
    described: Option<&'a str>,
}

/// Was ein erfolgreiches Discovery-Ergebnis nachlädt.
struct DiscoveredTools {
    /// Interne Namen in Ergebnisreihenfolge. Zu jedem steht nach
    /// [`load_discovered_tools`] eine Definition in `request.tools`.
    names: Vec<String>,
    /// Was die Referenzen nicht enthalten; `None`, wenn nichts fehlt.
    text: Option<String>,
}

/// Erweitert `request.tools` um die Definitionen, die Discovery-Ergebnisse im
/// Verlauf nennen, und legt fest, welche Tools `defer_loading` tragen.
///
/// # Description
/// harw-core bietet ein gefundenes Tool nur vorübergehend an (bis zur nächsten
/// Nutzernachricht oder bis neuere Funde es verdrängen). Das Ergebnis im
/// Verlauf muss trotzdem bytegleich bleiben, sonst ist ab dort jeder
/// Cache-Eintrag verloren. Solange ein vollständiges Ergebnis im Verlauf
/// steht, bleibt seine Definition daher im Request, notfalls aus dem Ergebnis
/// selbst. Das erteilt kein Recht: harw-core prüft Zulassung und Freigabe bei
/// jedem Aufruf.
///
/// Danach enthält `request.tools` die übrigen angebotenen Tools, dahinter die
/// nachgeladenen in Verlaufsreihenfolge und zuletzt zurückgehaltene. Letztere
/// nennt nur ein gekürztes Ergebnis, oder ihre Definition ist zu groß. Auch sie
/// brauchen eine Referenz, denn ein Tool mit `defer_loading` ohne Referenz
/// sieht das Modell nicht. Sie gilt nur, solange harw-core das Tool anbietet;
/// danach wird aus dem Ergebnis wieder Text, und der Cache gilt nur bis dort.
///
/// Ohne beide Discovery-Tools bleibt der Request unverändert: Nur dann hält
/// harw-core Tools zurück. Sonst standen alle von Anfang an im Präfix. Damit
/// bleibt auch immer mindestens ein Tool ohne `defer_loading`, wie es die API
/// verlangt.
fn load_discovered_tools(request: &mut ModelRequest) -> Discovery {
    let offered: BTreeMap<&str, &ToolSpec> = request
        .tools
        .iter()
        .map(|spec| (spec.name(), spec))
        .collect();
    if !offered.contains_key(TOOL_DISCOVER_NAME) || !offered.contains_key(TOOL_DESCRIBE_NAME) {
        return Discovery::default();
    }

    let history = request.history.to_model_messages();
    let mut calls: BTreeMap<&str, (&str, &Value)> = BTreeMap::new();
    let mut complete: Vec<(usize, DiscoveryResult)> = Vec::new();
    let mut shortened: Vec<ShortenedResult<'_>> = Vec::new();
    let mut last_user: Option<usize> = None;
    for (index, message) in history.iter().enumerate() {
        match message {
            harw_core::ModelMessage::User { .. } => last_user = Some(index),
            harw_core::ModelMessage::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                calls.insert(call_id.as_str(), (name.as_str(), arguments));
            }
            harw_core::ModelMessage::ToolResult {
                call_id,
                result: ToolCallResult::Success { value },
            } => {
                let Some((tool, arguments)) = calls.get(call_id.as_str()).copied() else {
                    continue;
                };
                let is_discover = tool == TOOL_DISCOVER_NAME;
                if !is_discover && tool != TOOL_DESCRIBE_NAME {
                    continue;
                }
                let text = match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                match parse_discovery(is_discover, &text) {
                    Some(result) => complete.push((index, result)),
                    None => {
                        let described = arguments
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|_| !is_discover);
                        shortened.push(ShortenedResult {
                            index,
                            text,
                            described,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    if complete.is_empty() && shortened.is_empty() {
        return Discovery::default();
    }

    // Der erste Fund bestimmt den Platz, die neueste Definition den Inhalt.
    let mut candidates: Vec<&str> = Vec::new();
    let mut definitions: BTreeMap<&str, Option<ToolSpec>> = BTreeMap::new();
    for definition in complete.iter().flat_map(|(_, result)| result.described()) {
        let Some(name) = definition.get("name").and_then(Value::as_str) else {
            continue;
        };
        let known = definitions.entry(name).or_insert_with(|| {
            candidates.push(name);
            None
        });
        if let Some(spec) = parse_definition(definition) {
            *known = Some(spec);
        }
    }

    let codec = ToolNameCodec::default();
    let mut wire_names: BTreeMap<String, usize> = BTreeMap::new();
    for name in offered
        .keys()
        .chain(definitions.keys())
        .copied()
        .collect::<BTreeSet<&str>>()
    {
        *wire_names.entry(codec.encode(name)).or_default() += 1;
    }

    let mut loaded: Vec<ToolSpec> = Vec::new();
    let mut loaded_names: BTreeSet<String> = BTreeSet::new();
    let mut oversized: BTreeSet<String> = BTreeSet::new();
    let mut count = 0_usize;
    let mut bytes = 0_usize;
    for name in candidates {
        if !is_loadable_name(name) || wire_names.get(&codec.encode(name)) != Some(&1) {
            continue;
        }
        let current = offered.get(name);
        let definition = match current {
            Some(spec) => canonical_definition(spec),
            None => definitions.remove(name).flatten(),
        };
        let Some(definition) = definition else {
            continue;
        };
        let Ok(size) = serde_json::to_vec(&definition).map(|json| json.len()) else {
            continue;
        };
        if size > MAX_LOADED_DEFINITION_BYTES {
            oversized.insert(name.to_owned());
            continue;
        }
        // Angebotene Tools über dem Budget zählen nicht mit: So hängt kein
        // anderes Tool davon ab, was gerade angeboten wird.
        if count < MAX_LOADED_DEFINITIONS
            && bytes.saturating_add(size) <= MAX_LOADED_DEFINITIONS_BYTES
        {
            count += 1;
            bytes += size;
        } else if current.is_none() {
            continue;
        }
        loaded_names.insert(name.to_owned());
        loaded.push(definition);
    }

    let mut remaining: Vec<ToolSpec> = Vec::new();
    let mut withheld: Vec<ToolSpec> = Vec::new();
    for spec in std::mem::take(&mut request.tools) {
        let name = spec.name();
        if loaded_names.contains(name) {
            continue;
        }
        if is_loadable_name(name)
            && (oversized.contains(name) || shortened.iter().any(|result| result.mentions(name)))
        {
            withheld.push(spec);
        } else {
            remaining.push(spec);
        }
    }

    let mut deferred = loaded_names;
    // Eine zu große Definition stammt aus einem vollständigen Ergebnis.
    deferred.extend(
        withheld
            .iter()
            .map(|spec| spec.name())
            .filter(|name| oversized.contains(*name))
            .map(str::to_owned),
    );
    let mut results: BTreeMap<usize, DiscoveredTools> = complete
        .iter()
        .filter_map(|(index, result)| result.loaded_tools(&deferred).map(|tools| (*index, tools)))
        .collect();
    for spec in &withheld {
        let name = spec.name();
        if !deferred.insert(name.to_owned()) {
            continue;
        }
        for result in referencing_results(&shortened, last_user, name) {
            results
                .entry(result.index)
                .or_insert_with(|| DiscoveredTools {
                    names: Vec::new(),
                    text: Some(result.text.clone()),
                })
                .names
                .push(name.to_owned());
        }
    }
    remaining.extend(loaded);
    remaining.extend(withheld);
    request.tools = remaining;
    Discovery { results, deferred }
}

/// Die gekürzten Ergebnisse, die auf das angebotene Tool `name` verweisen.
///
/// # Description
/// harw-core bietet ein Tool bis zur nächsten Nutzernachricht an. Daher zählen
/// alle Ergebnisse danach, die es nennen: Ein weiterer Fund ändert so die
/// früheren nicht. Gibt es keines, zählt das neueste davor.
fn referencing_results<'r, 'a>(
    shortened: &'r [ShortenedResult<'a>],
    last_user: Option<usize>,
    name: &str,
) -> Vec<&'r ShortenedResult<'a>> {
    let mentioning: Vec<&ShortenedResult<'a>> = shortened
        .iter()
        .filter(|result| result.mentions(name))
        .collect();
    let first = mentioning
        .partition_point(|result| last_user.is_some_and(|user| result.index < user))
        .min(mentioning.len().saturating_sub(1));
    mentioning.get(first..).unwrap_or_default().to_vec()
}

/// Ein vollständiges Ergebnis von `tool.discover` oder `tool.describe`.
struct DiscoveryResult {
    is_discover: bool,
    value: Value,
    /// Hinweis des Harness, der hinter dem Ergebnis steht.
    hint: Option<String>,
}

/// Liest den Ergebnistext eines Discovery-Tools. `None`, wenn er gekürzt oder
/// aus anderem Grund kein vollständiges JSON-Objekt ist.
///
/// # Description
/// harw-core hängt Hinweise mit einer Leerzeile an Ergebnisse an. Ein solches
/// Ergebnis ist weiterhin vollständig; jeder andere Rest macht es unbrauchbar.
/// Liegen beide Schnittstellen einer Kürzung in JSON-Strings, bleibt der Text
/// gültiges JSON, vermischt aber zwei Definitionen. Daher gilt auch JSON mit
/// dem Platzhalter darin als gekürzt.
fn parse_discovery(is_discover: bool, text: &str) -> Option<DiscoveryResult> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = stream.next()?.ok()?;
    let end = stream.byte_offset();
    if text.get(..end)?.contains(SHORTENED_RESULT_MARKER) {
        return None;
    }
    let rest = text.get(end..)?;
    let hint = if rest.is_empty() {
        None
    } else {
        Some(rest.strip_prefix("\n\n")?)
    };
    value.is_object().then(|| DiscoveryResult {
        is_discover,
        value,
        hint: hint.filter(|hint| !hint.is_empty()).map(str::to_owned),
    })
}

impl DiscoveryResult {
    /// Die Definitionen des Ergebnisses: `described_tools` einer Seite oder
    /// eines Batches, bei `tool.describe` das Ergebnis selbst.
    fn described(&self) -> &[Value] {
        if self.is_discover {
            self.value
                .get("described_tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
        } else {
            std::slice::from_ref(&self.value)
        }
    }

    /// `None`, wenn keine Definition des Ergebnisses nachgeladen ist; es
    /// bleibt dann vollständig Text.
    fn loaded_tools(&self, loaded: &BTreeSet<String>) -> Option<DiscoveredTools> {
        let mut names: Vec<String> = Vec::new();
        for name in self
            .described()
            .iter()
            .filter_map(|definition| definition.get("name").and_then(Value::as_str))
        {
            if loaded.contains(name) && !names.iter().any(|known| known == name) {
                names.push(name.to_owned());
            }
        }
        if names.is_empty() {
            return None;
        }
        let details = self.unreferenced_details(&names).map(|it| it.to_string());
        let text = match (details, self.hint.as_deref()) {
            (Some(details), Some(hint)) => Some(format!("{details}\n\n{hint}")),
            (details, hint) => details.or_else(|| hint.map(str::to_owned)),
        };
        Some(DiscoveredTools { names, text })
    }

    /// Weitere Treffer (nur Namen), Suchbegriffe und Cursor, die den
    /// Referenzen auf `names` fehlen. Beschreibungen und Schemas stehen nie
    /// darin. `None`, wenn nichts fehlt.
    fn unreferenced_details(&self, names: &[String]) -> Option<Value> {
        if !self.is_discover {
            return None;
        }
        let Some(pages) = self.value.get("results").and_then(Value::as_array) else {
            let page = page_details(&self.value, names);
            return (!page.is_empty()).then_some(Value::Object(page));
        };
        let pages: Vec<Value> = pages
            .iter()
            .filter_map(|page| {
                let mut details = page_details(page, names);
                let matched = page
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| !tools.is_empty());
                if !matched && details.is_empty() {
                    details.insert("matches".to_owned(), Value::from(0));
                }
                if details.is_empty() {
                    return None;
                }
                if let Some(query) = page.get("query") {
                    details.insert("query".to_owned(), query.clone());
                }
                Some(Value::Object(details))
            })
            .collect();
        (!pages.is_empty()).then(|| serde_json::json!({ "results": pages }))
    }
}

/// Nicht referenzierte Treffer und Cursor einer Ergebnisseite.
fn page_details(page: &Value, names: &[String]) -> serde_json::Map<String, Value> {
    let mut details = serde_json::Map::new();
    let others: Vec<Value> = page
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|tool| !names.iter().any(|name| name == tool))
        .map(Value::from)
        .collect();
    if !others.is_empty() {
        details.insert("other_matches".to_owned(), Value::Array(others));
    }
    if let Some(cursor) = page.get("next_cursor").filter(|cursor| !cursor.is_null()) {
        details.insert("next_cursor".to_owned(), cursor.clone());
    }
    details
}

/// Liest eine Definition, wie sie Discovery-Ergebnisse enthalten. `None`, wenn
/// sie unvollständig ist oder ihre Parameter kein Objekt-Schema sind.
fn parse_definition(definition: &Value) -> Option<ToolSpec> {
    if definition.get("type").and_then(Value::as_str) != Some("function") {
        return None;
    }
    let name = definition.get("name")?.as_str()?;
    let description = definition.get("description")?.as_str()?;
    let parameters: JsonSchema =
        serde_json::from_value(definition.get("parameters")?.clone()).ok()?;
    if parameters.schema_type != Some(JsonSchemaType::Object) {
        return None;
    }
    let strict = match definition.get("strict") {
        Some(strict) => strict.as_bool()?,
        None => false,
    };
    Some(ToolSpec::Function(FunctionToolSpec {
        name: ToolName::new(name),
        description: description.to_owned(),
        parameters,
        strict,
    }))
}

/// Führt ein angebotenes Tool durch dieselbe JSON-Form wie eine Definition aus
/// dem Verlauf. Sonst wichen etwa `default: null` oder Gleitkommazahlen ab,
/// sobald das Tool nicht mehr angeboten wird.
fn canonical_definition(spec: &ToolSpec) -> Option<ToolSpec> {
    let json = serde_json::to_string(spec).ok()?;
    parse_definition(&serde_json::from_str(&json).ok()?)
}

/// `true` für einen gültigen Namen, der nicht ohnehin von Anfang an im Präfix
/// steht (residente Tools und die Tools zur Übergabe an Agenten).
fn is_loadable_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
        && !RESIDENT_TOOL_NAMES.contains(&name)
        && !name.starts_with(harw_core::turn_loop::HANDOFF_PREFIX)
        && name != harw_core::turn_loop::AGENTS_DELEGATE_TOOL
        && name != harw_core::turn_loop::AGENTS_CATALOG_TOOL
}

impl ShortenedResult<'_> {
    /// `true`, wenn das Ergebnis `name` als JSON-String enthält oder die
    /// Beschreibung genau dieses Tools war.
    fn mentions(&self, name: &str) -> bool {
        self.described == Some(name)
            || serde_json::to_string(name).is_ok_and(|literal| self.text.contains(&literal))
    }
}

/// Hängt zurückgestellte Discovery-Texte hinter die `tool_result`-Blöcke der
/// offenen User-Nachricht; die API verlangt `tool_result`-Blöcke zuerst.
fn flush_discovery_text(messages: &mut Vec<Value>, pending: &mut Vec<String>) {
    for text in pending.drain(..) {
        push_content_block(
            messages,
            "user",
            serde_json::json!({ "type": "text", "text": text }),
        );
    }
}

/// Hängt einen Content-Block an die letzte Nachricht derselben Rolle an oder
/// beginnt eine neue Nachricht.
///
/// # Description
/// Die Messages-API verlangt abwechselnde Rollen: mehrere `tool_use`-Blöcke
/// eines Modell-Turns gehören in **eine** Assistant-Nachricht, die zugehörigen
/// `tool_result`-Blöcke in **eine** darauffolgende User-Nachricht. Im Verlauf
/// stehen sie dagegen als einzelne Einträge (erst alle Calls, dann alle
/// Ergebnisse), weil der Turn-Loop parallele Calls so protokolliert. Diese
/// Funktion führt beides wieder zusammen. Nachrichten mit Text-Content
/// (`content` als String) werden nie erweitert, sodass ein Textbeitrag eine
/// Gruppe zuverlässig beendet.
///
/// # Arguments
/// - `messages` (`&mut Vec<Value>`): der bisher aufgebaute Nachrichtenverlauf.
/// - `role` (`&str`): `"assistant"` für `tool_use`, `"user"` für `tool_result`.
/// - `block` (`Value`): der anzuhängende Content-Block.
fn push_content_block(messages: &mut Vec<Value>, role: &str, block: Value) {
    let open_group = messages
        .last_mut()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some(role))
        .and_then(|message| message.get_mut("content"))
        .and_then(Value::as_array_mut);
    match open_group {
        Some(content) => content.push(block),
        None => messages.push(serde_json::json!({ "role": role, "content": [block] })),
    }
}

/// Baut den Anthropic-Messages-Request-Body aus einem [`ModelRequest`].
///
/// # Description
/// System-Prompt + Instruction-Fragmente werden zum `system`-Feld
/// zusammengefasst; der Verlauf wird auf `messages[]` projiziert:
/// - `User` → `user` mit reinem Text-Content.
/// - `BackgroundData` → eigener Eingabeblock mit bereits geschütztem Dateninhalt.
/// - `Assistant` → `assistant` mit reinem Text-Content.
/// - `ToolCall` → `assistant`-Message mit einem `tool_use`-Content-Block
///   (`{"type":"tool_use","id":<call_id>,"name":<tool_name>,"input":<args>}`).
/// - `ToolResult` → `user`-Message mit einem `tool_result`-Content-Block
///   (`{"type":"tool_result","tool_use_id":<call_id>,"content":<text>}`),
///   plus `"is_error":true` bei `Err`. `<text>` entsteht — wie im
///   OpenAI-kompatiblen Pfad — ausschließlich über
///   [`harw_core::envelope::render_tool_result`] (Trust-Hülle für
///   `Untrusted`, Byte-Deckel `request.tool_result_max_bytes`, sonst
///   [`DEFAULT_TOOL_RESULT_MAX_BYTES`]).
///
/// - `request.data_block` (sofern nicht leer bzw. nicht nur Whitespace) →
///   `{"type":"text","text":<data_block>}` als letzter Content-Block einer
///   `user`-Message: hängt hinter den `tool_result`-Blöcken eines
///   abschließenden `user`-Turns an, sonst eröffnet er eine neue
///   `user`-Message. Der Datenblock fließt nie in `system`.
///
/// `request.tools` wird — sofern nicht leer — via [`build_anthropic_tools`]
/// auf `body["tools"]` abgebildet; bei leerem Tool-Set bleibt das Feld unset
/// (bestehendes Verhalten für Requests ohne Tools). Rein und I/O-frei, daher
/// direkt testbar.
///
/// Der Endpoint ist hier unbekannt, daher enthält der Body nie
/// `defer_loading` oder `tool_reference`; das entscheidet der sendende
/// Provider je Request-Ziel.
///
/// Ist `request.reasoning_effort` `Some(effort)`, schlägt die Funktion das
/// Modell in der Capability-Tabelle [`crate::anthropic_caps`] nach
/// ([`anthropic_caps::lookup`]):
/// - Akzeptiert das Modell `thinking: {"type": "adaptive"}`
///   ([`anthropic_caps::ThinkingSupport::Adaptive`]), wird dieses Top-Level-
///   Feld gesetzt (aktuelles Anthropic-Wire-Schema — NICHT das veraltete
///   `{"type": "enabled", "budget_tokens": N}`-Schema, das der Harness mangels
///   ableitbarem Token-Budget nicht sendet).
/// - Liefert [`anthropic_caps::effort_wire_value`] für dieses Modell einen
///   Wert, wird zusätzlich `output_config: {"effort": <Wert>}` gesetzt — das
///   ist unabhängig vom `thinking`-Feld möglich (manche Modelle akzeptieren
///   `effort` ohne `adaptive`-Thinking).
/// - Unbekannte Modelle (`lookup` liefert `None`) und Modelle ohne die
///   jeweilige Fähigkeit bekommen das betreffende Feld gar nicht (fail
///   closed — ein falsches `thinking`- oder `effort`-Feld erzeugt HTTP 400).
///
/// Ist `request.reasoning_effort` `None`, bleiben beide Felder unset.
///
/// Die Ausgabe-Obergrenze ist `request.max_output_tokens`, sofern gesetzt
/// und > 0, sonst der Provider-Default `max_tokens`. Sie wird über
/// [`anthropic_caps::clamp_max_tokens`] auf das Ausgabe-Limit des Modells
/// geklemmt, bevor sie auf `body["max_tokens"]` landet. Die Klemme erkennt
/// auch Gateway-, Bedrock- und datierte Schreibweisen; für unbekannte Modelle
/// bleibt der Wert unverändert.
///
/// # Arguments
/// - `model` (`&str`): Modell-/Deployment-Name für das `model`-Feld.
/// - `max_tokens` (`u32`): Provider-Default der Ausgabe-Token-Obergrenze
///   (vor Clamping), greift nur ohne `request.max_output_tokens`.
/// - `request` (`&ModelRequest`): Quelle für System-Prompt, Fragmente,
///   Verlauf, Tools und optionales `reasoning_effort`.
///
/// # Returns
/// Ein [`serde_json::Value`]-Objekt, direkt als Request-Body serialisierbar.
#[must_use]
pub fn build_messages_body(model: &str, max_tokens: u32, request: &ModelRequest) -> Value {
    build_messages_body_for(model, max_tokens, request, &Discovery::default())
}

/// [`build_messages_body`] für einen Request, den [`load_discovered_tools`]
/// bereits um die nachgeladenen Tools erweitert hat.
///
/// # Description
/// Mit [`Discovery::default`] entsteht genau der Body von
/// [`build_messages_body`]. Sonst weichen nur diese Stellen ab:
/// - `ToolResult` aus `discovery.results` → der `content` des
///   `tool_result`-Blocks besteht nur aus
///   `{"type":"tool_reference","tool_name":<wire_name>}`-Blöcken. Was die
///   Referenzen nicht enthalten (weitere Treffer, Cursor, Hinweise), folgt
///   knapp gerendert als eigener `text`-Block hinter allen
///   `tool_result`-Blöcken derselben Nachricht. Fehlt nichts, entfällt er:
///   Text direkt hinter Tool-Ergebnissen kann zu leeren Antworten führen.
/// - `tools` → die Tools aus `discovery.deferred` stehen am Ende mit
///   `"defer_loading": true` (siehe [`build_anthropic_tools`]).
///
/// So bleiben `system`, die übrigen Tools und alle früheren Nachrichten nach
/// einer Discovery bytegleich, auch wenn die gefundenen Tools später nicht mehr
/// angeboten werden.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool>
fn build_messages_body_for(
    model: &str,
    max_tokens: u32,
    request: &ModelRequest,
    discovery: &Discovery,
) -> Value {
    let mut system = request.system_prompt.clone();
    for fragment in &request.instruction_fragments {
        system.push('\n');
        system.push_str(fragment);
    }

    // Interne Namen wie `fs.read` verletzen Anthropics Namensmuster.
    let names = ToolNameCodec::for_request(request);
    let mut renderer = super::ToolResultRenderer::new(request);
    if request.tool_result_max_bytes.is_none() {
        renderer.max_bytes = DEFAULT_TOOL_RESULT_MAX_BYTES;
    }
    let history = request.history.to_model_messages();
    let mut pending_text: Vec<String> = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    for (index, message) in history.into_iter().enumerate() {
        if !matches!(message, harw_core::ModelMessage::ToolResult { .. }) {
            flush_discovery_text(&mut messages, &mut pending_text);
        }
        match message {
            harw_core::ModelMessage::User { text, images } => {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": crate::images::anthropic_user_content(text, &images),
                }));
            }
            harw_core::ModelMessage::BackgroundData { text } => {
                messages.push(serde_json::json!({ "role": "user", "content": text }));
            }
            harw_core::ModelMessage::Assistant { text } => {
                messages.push(serde_json::json!({ "role": "assistant", "content": text }));
            }
            harw_core::ModelMessage::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                push_content_block(
                    &mut messages,
                    "assistant",
                    serde_json::json!({
                        "type": "tool_use",
                        "id": call_id.as_str(),
                        "name": names.encode(&name),
                        "input": arguments,
                    }),
                );
            }
            harw_core::ModelMessage::ToolResult { call_id, result } => {
                if let Some(loaded) = discovery.results.get(&index) {
                    if let Some(text) = &loaded.text {
                        let text = ToolCallResult::success(Value::String(text.clone()));
                        pending_text.push(renderer.render(&call_id, &text));
                    }
                    let references: Vec<Value> = loaded
                        .names
                        .iter()
                        .map(|name| {
                            serde_json::json!({
                                "type": "tool_reference",
                                "tool_name": names.encode(name),
                            })
                        })
                        .collect();
                    push_content_block(
                        &mut messages,
                        "user",
                        serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": call_id.as_str(),
                            "content": references,
                        }),
                    );
                    continue;
                }
                let is_error = matches!(result, ToolCallResult::Error { .. });
                let content = renderer.render(&call_id, &result);
                let mut block = serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": call_id.as_str(),
                    "content": content,
                });
                if is_error {
                    block["is_error"] = Value::Bool(true);
                }
                push_content_block(&mut messages, "user", block);
            }
        }
    }

    flush_discovery_text(&mut messages, &mut pending_text);

    if let Some(data_block) = super::non_empty_data_block(request) {
        push_content_block(
            &mut messages,
            "user",
            serde_json::json!({ "type": "text", "text": data_block }),
        );
    }

    let requested = request
        .max_output_tokens
        .filter(|tokens| *tokens > 0)
        .unwrap_or(max_tokens);
    let max_tokens = crate::anthropic_caps::clamp_max_tokens(model, requested);
    let mut body = serde_json::json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": messages,
    });
    if !system.is_empty() {
        body["system"] = Value::String(system);
    }
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(build_anthropic_tools(
            &request.tools,
            &names,
            &discovery.deferred,
        ));
    }
    if let Some(effort) = request.reasoning_effort
        && let Some(caps) = crate::anthropic_caps::lookup(model)
    {
        if caps.thinking == crate::anthropic_caps::ThinkingSupport::Adaptive {
            body["thinking"] = serde_json::json!({"type": "adaptive"});
        }
        // Minimal → thinking (falls gesetzt) bleibt aktiv, aber
        // output_config.effort wird weggelassen; das Modell wählt den
        // Denkaufwand selbst. effort_wire_value liefert dafür bereits `None`.
        if let Some(level) = crate::anthropic_caps::effort_wire_value(caps, effort) {
            body["output_config"] = serde_json::json!({"effort": level});
        }
        // Unbekannte Modelle (lookup == None) bekommen weder thinking noch
        // output_config — fail closed, siehe Modul-Doku von anthropic_caps.
    }
    body
}

/// Extrahiert den Assistant-Text aus einer nicht-gestreamten Messages-Antwort.
///
/// # Description
/// Sammelt alle `content[]`-Blöcke vom Typ `text` und verbindet ihren `text`.
///
/// # Returns
/// `Some(text)` oder `None`, wenn kein nicht-leerer Text vorliegt.
#[must_use]
pub fn extract_anthropic_text(body: &Value) -> Option<String> {
    let content = body.get("content")?.as_array()?;
    let mut text = String::new();
    for block in content {
        if block.get("type").and_then(Value::as_str) == Some("text")
            && let Some(chunk) = block.get("text").and_then(Value::as_str)
        {
            text.push_str(chunk);
        }
    }
    if text.is_empty() { None } else { Some(text) }
}

/// Extrahiert die vom Modell angeforderten Tool-Calls aus einer
/// nicht-gestreamten Messages-Antwort.
///
/// # Description
/// Durchsucht `content[]` nach Blöcken vom Typ `tool_use` und mappt
/// `id → call_id`, `name → name`, `input → arguments`. Blöcke mit fehlendem
/// `id` oder `name` müssen als Strings vorhanden sein; unvollständige
/// `tool_use`-Blöcke werden fail-closed abgelehnt.
///
/// # Arguments
/// - `body` (`&Value`): der bereits geparste JSON-Response-Body.
///
/// # Returns
/// Einen `Vec<ToolCall>`, leer wenn kein `content`-Array oder keine
/// `tool_use`-Blöcke vorhanden sind. Eine fehlerhafte `tool_use`-Antwort mit
/// fehlendem oder nicht-stringförmigem `id`/`name` oder fehlendem bzw.
/// nicht-objektförmigem `input` wird als ungültige Provider-Antwort
/// fail-closed abgelehnt.
/// Fehler beim fail-closed Parsen eines Anthropic-`tool_use`-Blocks.
#[derive(Debug, PartialEq, Eq)]
pub enum AnthropicToolCallParseError {
    MissingId,
    MissingName,
    InvalidInput,
}

impl fmt::Display for AnthropicToolCallParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingId => "Anthropic tool-use id must be a string",
            Self::MissingName => "Anthropic tool-use name must be a string",
            Self::InvalidInput => "Anthropic tool-use input must be an object",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for AnthropicToolCallParseError {}

pub fn extract_anthropic_tool_calls(
    body: &Value,
) -> Result<Vec<ToolCall>, AnthropicToolCallParseError> {
    let Some(content) = body.get("content").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut calls = Vec::new();
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            continue;
        }

        let Some(arguments) = block
            .get("input")
            .filter(|value| value.is_object())
            .cloned()
        else {
            return Err(AnthropicToolCallParseError::InvalidInput);
        };
        let Some(id) = block.get("id").and_then(Value::as_str) else {
            return Err(AnthropicToolCallParseError::MissingId);
        };
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            return Err(AnthropicToolCallParseError::MissingName);
        };
        calls.push(ToolCall {
            id: ToolCallId::from_str(id.to_owned()),
            name: ToolName::new(name.to_owned()),
            arguments,
        });
    }
    Ok(calls)
}

/// Extrahiert die Token-Nutzung aus einer nicht-gestreamten Messages-Antwort.
///
/// # Description
/// Liest das Top-Level-`usage`-Objekt der Anthropic-Messages-Antwort:
/// `input_tokens` und `output_tokens` direkt, `cached_tokens` aus
/// `cache_read_input_tokens`. Anthropic liefert keine separaten
/// Reasoning-Token-Zähler — Extended-Thinking-Tokens sind bereits in
/// `output_tokens` enthalten, daher bleibt `reasoning_tokens` immer `None`.
///
/// Ein fehlendes `usage`-Objekt oder fehlende Einzelfelder führen zu `0`
/// (bzw. `None` für `cached_tokens`), nie zu einem Panic — passend zum
/// restlichen Parsing-Stil dieser Datei (`Option`-Kombinatoren statt
/// `unwrap`/`expect`).
///
/// # Arguments
/// - `body` (`&Value`): der bereits geparste JSON-Response-Body.
///
/// # Returns
/// Ein [`TokenUsage`] mit den extrahierten (oder default-mäßig genullten)
/// Werten. `cached_tokens` ist `None` genau dann, wenn
/// `cache_read_input_tokens` im Body fehlt — ein explizit übermittelter
/// Wert von `0` ist ein gültiger, gemessener Wert und bleibt `Some(0)`.
#[must_use]
pub fn extract_anthropic_usage(body: &Value) -> TokenUsage {
    let input_tokens = body
        .get("usage")
        .and_then(|usage| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let output_tokens = body
        .get("usage")
        .and_then(|usage| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = body
        .get("usage")
        .and_then(|usage| usage.get("cache_read_input_tokens"))
        .and_then(Value::as_u64);
    let cache_write_tokens = body
        .get("usage")
        .and_then(|usage| usage.get("cache_creation_input_tokens"))
        .and_then(Value::as_u64);

    TokenUsage {
        input_tokens,
        output_tokens,
        reasoning_tokens: None,
        cached_tokens,
        cache_write_tokens,
        cache_separate: true,
    }
}

/// Übersetzt Anthropics Top-Level-`stop_reason` in [`StopReason`].
///
/// # Description
/// Liest `body.stop_reason` (String) einer nicht-gestreamten
/// Messages-Antwort und mappt sie auf die provider-neutrale Variante.
/// Ein fehlender oder unbekannter Wert wird nicht verworfen: bekannte
/// Anthropic-Werte werden 1:1 gemappt, ein unbekannter String landet in
/// [`StopReason::Other`], und ein komplett fehlendes Feld fällt auf
/// [`StopReason::EndTurn`] zurück (Default-Verhalten bei regulärer Antwort).
/// `model_context_window_exceeded` (Eingabe + Ausgabe haben das
/// Kontextfenster erreicht) wird zu [`StopReason::ContextWindowExceeded`],
/// damit der Turn-Loop eine Notfall-Kompaktierung auslösen kann.
///
/// # Arguments
/// - `body` (`&Value`): der bereits geparste JSON-Response-Body.
///
/// # Returns
/// Die gemappte [`StopReason`].
#[must_use]
pub fn extract_anthropic_stop_reason(body: &Value) -> StopReason {
    match body.get("stop_reason").and_then(Value::as_str) {
        Some("end_turn") => StopReason::EndTurn,
        Some("tool_use") => StopReason::ToolUse,
        Some("max_tokens") => StopReason::MaxTokens,
        Some("stop_sequence") => StopReason::StopSequence,
        Some("pause_turn") => StopReason::PauseTurn,
        Some("refusal") => StopReason::Refusal {
            detail: body
                .get("stop_details")
                .and_then(Value::as_object)
                .filter(|details| {
                    details
                        .get("type")
                        .is_none_or(|kind| kind.as_str() == Some("refusal"))
                })
                .and_then(|details| details.get("explanation"))
                .and_then(Value::as_str)
                .and_then(crate::error::sanitize_refusal_detail),
        },
        Some("model_context_window_exceeded") => StopReason::ContextWindowExceeded,
        Some(other) => StopReason::Other(other.to_owned()),
        None => StopReason::EndTurn,
    }
}

/// Extrahiert opake Denkblöcke (`thinking`/`redacted_thinking`) aus einer
/// nicht-gestreamten Messages-Antwort (G-015).
///
/// # Description
/// Sammelt alle `content[]`-Blöcke vom Typ `thinking` oder
/// `redacted_thinking` unverändert (als rohe `serde_json::Value`) in
/// Aufrufreihenfolge, damit sie im nächsten Tool-Loop-Turn byte-identisch
/// zurückgespielt werden können.
///
/// # Arguments
/// - `body` (`&Value`): der bereits geparste JSON-Response-Body.
/// - `model` (`&str`): die für den Request verwendete Modell-ID, zur
///   Provenance-Markierung im zurückgegebenen [`OpaqueReasoning`].
///
/// # Returns
/// `Some(OpaqueReasoning)` mit `provider: "anthropic"`, wenn mindestens ein
/// Denkblock vorhanden ist; sonst `None` (kein Extended Thinking in der
/// Antwort).
#[must_use]
pub fn extract_anthropic_reasoning(body: &Value, model: &str) -> Option<OpaqueReasoning> {
    let content = body.get("content")?.as_array()?;
    let blocks: Vec<Value> = content
        .iter()
        .filter(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("thinking") | Some("redacted_thinking")
            )
        })
        .cloned()
        .collect();
    if blocks.is_empty() {
        None
    } else {
        Some(OpaqueReasoning {
            provider: "anthropic".to_owned(),
            model: model.to_owned(),
            blocks,
        })
    }
}

/// Setzt die Auth-Header des Credentials; alle Credential-Werte sind als
/// sensitiv markiert (`x-api-key` und OAuth-`authorization` über
/// [`super::sensitive_header_value`], `bearer_auth` in reqwest selbst).
fn apply_anthropic_credential(
    builder: reqwest::RequestBuilder,
    credential: &AnthropicCredential,
) -> Result<reqwest::RequestBuilder, ModelError> {
    Ok(match credential {
        AnthropicCredential::ApiKey(secret) => builder.header(
            "x-api-key",
            super::sensitive_header_value(secret.expose_secret())?,
        ),
        AnthropicCredential::Bearer(secret) => builder.bearer_auth(secret.expose_secret()),
        AnthropicCredential::OAuth(secret) => builder
            .header(
                "authorization",
                super::sensitive_header_value(&format!("Bearer {}", secret.expose_secret()))?,
            )
            .header("anthropic-beta", ANTHROPIC_OAUTH_BETA),
    })
}

/// Hängt die konfigurierten Zusatz-Header an und, falls der Body
/// `thinking.block_binding` trägt, den zugehörigen Beta-Header. Die API liest
/// wiederholte `anthropic-beta`-Header gemeinsam; ein dort bereits genannter
/// Name wird nicht erneut gesendet.
fn apply_custom_headers(
    mut builder: reqwest::RequestBuilder,
    custom_headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)>,
    binding_controls: bool,
) -> reqwest::RequestBuilder {
    let already_listed = custom_headers.iter().any(|(name, value)| {
        name.as_str() == "anthropic-beta"
            && value.to_str().is_ok_and(|betas| {
                betas
                    .split(',')
                    .any(|beta| beta.trim() == THINKING_BINDING_BETA)
            })
    });
    for (name, value) in custom_headers {
        builder = builder.header(name, value);
    }
    if binding_controls && !already_listed {
        builder = builder.header("anthropic-beta", THINKING_BINDING_BETA);
    }
    builder
}

/// Legt fest, was die API mit wiedergegebenem Thinking tut, dessen Präfix aus
/// ihrer Sicht doch nicht passt.
///
/// # Description
/// Nur eine Absicherung für Unterschiede, die harw nicht sehen kann: veraltete
/// Blöcke entfernt bereits [`crate::anthropic_replay`]. Das Feld geht nur an
/// die offizielle API und nur mit adaptivem Thinking; mit `disabled` oder
/// `between_tools` und ohne den Beta-Header lehnt sie es mit HTTP 400 ab. Bei
/// Modellen mit Präfixprüfung ist ein fehlendes `thinking` gleichbedeutend mit
/// `adaptive`.
/// <https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks>
///
/// # Returns
/// `true`, wenn das Feld gesetzt wurde und [`THINKING_BINDING_BETA`]
/// mitgesendet werden muss; sonst bleibt `wire` unverändert.
fn configure_thinking_binding(
    wire: &mut Value,
    endpoint: &str,
    replayed_thinking: bool,
    policy: crate::replay_bounds::ReplayPolicy,
) -> bool {
    if !replayed_thinking || !super::endpoint_is_official_host(endpoint, ANTHROPIC_API_HOST) {
        return false;
    }
    match wire.get("thinking") {
        None => wire["thinking"] = serde_json::json!({"type": "adaptive"}),
        Some(thinking) if thinking["type"] == "adaptive" => {}
        Some(_) => return false,
    }
    let behavior = match policy {
        crate::replay_bounds::ReplayPolicy::Degrade => "drop_block",
        crate::replay_bounds::ReplayPolicy::Strict => "error",
    };
    wire["thinking"]["block_binding"] = serde_json::json!({"prefix_mismatch_behavior": behavior});
    true
}

/// Übersetzt eine nicht-erfolgreiche Anthropic-Antwort in den
/// `ModelError`-Vertrag.
///
/// # Description
/// Nutzt dieselbe Klassifikation wie der OpenAI-kompatible Pfad
/// ([`crate::error::model_error_for_status`] plus
/// [`crate::error::retry_after_hint`] für `retry-after-ms`/`Retry-After`/
/// Body-Hinweis): 529 (overloaded) und 408/5xx → `Transient`, 401/403 →
/// `Auth`, Kontextlängen-/Kontingent-Fehler → `ContextLength`/
/// `QuotaExceeded`, zu viele oder zu große Bilder → `ImageLimit`, übrige 4xx →
/// `RequestFailed`. Einzige Abweichung: ein
/// kurzfristiges 429 wird wie bisher als [`ModelError::RateLimited`]
/// gemeldet (ebenfalls retryable); ohne Wartehinweis gilt der Fallback von
/// [`super::parse_retry_after`] (30 s).
///
/// # Arguments
/// - `status` (`u16`): HTTP-Status.
/// - `request_id` (`Option<&str>`): begrenzte Gateway-Request-ID.
/// - `retry_after` (`Option<&str>`): Wert des `Retry-After`-Headers.
/// - `retry_after_ms` (`Option<&str>`): Wert des `retry-after-ms`-Headers.
/// - `body` (`&str`): unvertrauenswürdiger Antwort-Body (nie im Ergebnis).
///
/// # Returns
/// Die passende [`ModelError`]-Variante.
fn anthropic_error_for_status(
    status: u16,
    request_id: Option<&str>,
    retry_after: Option<&str>,
    retry_after_ms: Option<&str>,
    body: &str,
) -> ModelError {
    let hint = crate::error::retry_after_hint(retry_after, retry_after_ms, body);
    match crate::error::model_error_for_status(status, request_id, hint, body) {
        ModelError::Transient {
            status: Some(429),
            retry_after_secs,
            message,
        } => ModelError::RateLimited {
            retry_after_secs: retry_after_secs
                .unwrap_or_else(|| super::parse_retry_after(retry_after, body).as_secs()),
            message,
        },
        other => other,
    }
}

/// Diagnose eines Anthropic-429 aus den `anthropic-ratelimit-*`-Headern.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct RateLimitDiagnosis {
    /// Späteste Reset-Zeit (in Sekunden ab jetzt) der erschöpften Limits.
    reset_secs: Option<u64>,
    /// Kurzbeschreibung der erschöpften Limits, z. B.
    /// „input-tokens 0/30000, Reset in 42 s".
    summary: Option<String>,
}

/// Liest aus den Antwort-Headern eines Anthropic-429, **welches** Limit
/// erschöpft ist und wann es zurückgesetzt wird.
///
/// # Description
/// - Klassische API-Limits `anthropic-ratelimit-{requests,input-tokens,
///   output-tokens,tokens}-{limit,remaining,reset}` (`reset` als RFC 3339):
///   gemeldet wird jede Dimension mit `remaining == 0`.
/// - Abo-/OAuth-Limits `anthropic-ratelimit-unified-{status,
///   representative-claim,reset}` (`reset` als Unix-Sekunden): gemeldet,
///   wenn `status` nicht `allowed` ist; bei `rejected` zählt `reset` auch
///   als Wartehinweis.
///
/// # Arguments
/// - `headers`: Antwort-Header.
/// - `now_epoch` (`f64`): aktuelle Unix-Zeit in Sekunden (injizierbar).
fn anthropic_rate_limit_diagnosis(
    headers: &reqwest::header::HeaderMap,
    now_epoch: f64,
) -> RateLimitDiagnosis {
    let header = |name: &str| super::header_string(headers, name);
    let seconds_until = |epoch: f64| -> u64 {
        let delta = (epoch - now_epoch).max(0.0).ceil();
        // Gedeckelt auf einen Tag, wie `retry_after_hint`.
        if delta >= 86_400.0 {
            86_400
        } else {
            delta as u64
        }
    };
    let mut parts: Vec<String> = Vec::new();
    let mut reset_secs: Option<u64> = None;
    for label in ["requests", "input-tokens", "output-tokens", "tokens"] {
        let prefix = format!("anthropic-ratelimit-{label}");
        let remaining = header(&format!("{prefix}-remaining"))
            .and_then(|value| value.trim().parse::<u64>().ok());
        if remaining != Some(0) {
            continue;
        }
        let limit =
            header(&format!("{prefix}-limit")).and_then(|value| value.trim().parse::<u64>().ok());
        let reset = header(&format!("{prefix}-reset"))
            .and_then(|value| crate::rate_limiter::parse_rfc3339_epoch_seconds(&value))
            .map(seconds_until);
        let mut part = match limit {
            Some(limit) => format!("{label} 0/{limit}"),
            None => format!("{label} erschöpft"),
        };
        if let Some(reset) = reset {
            part.push_str(&format!(", Reset in {reset} s"));
            reset_secs = Some(reset_secs.map_or(reset, |current| current.max(reset)));
        }
        parts.push(part);
    }
    if let Some(status) = header("anthropic-ratelimit-unified-status")
        .map(|value| value.trim().to_owned())
        .filter(|status| !status.is_empty() && status != "allowed")
    {
        let mut part = format!("Abo-Limit {status}");
        if let Some(claim) = header("anthropic-ratelimit-unified-representative-claim")
            .map(|value| value.trim().to_owned())
            .filter(|claim| !claim.is_empty())
        {
            part.push_str(&format!(" ({claim})"));
        }
        let reset = header("anthropic-ratelimit-unified-reset")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .map(seconds_until);
        if let Some(reset) = reset {
            part.push_str(&format!(", Reset in {reset} s"));
            if status == "rejected" {
                reset_secs = Some(reset_secs.map_or(reset, |current| current.max(reset)));
            }
        }
        parts.push(part);
    }
    RateLimitDiagnosis {
        reset_secs,
        summary: (!parts.is_empty()).then(|| {
            let joined: String = parts.join("; ").chars().take(300).collect();
            format!("Limit: {joined}")
        }),
    }
}

/// Ergänzt einen [`ModelError::RateLimited`] um die Header-Diagnose.
///
/// # Description
/// Die Meldung bekommt die Kurzbeschreibung angehängt. Fehlte ein
/// expliziter Wartehinweis (`retry-after`/`retry-after-ms`,
/// `has_header_hint == false`), wird die Reset-Zeit der erschöpften Limits
/// statt des pauschalen 30-s-Fallbacks zum Wartehinweis. Andere Fehler
/// bleiben unverändert.
fn apply_rate_limit_diagnosis(
    error: ModelError,
    diagnosis: &RateLimitDiagnosis,
    has_header_hint: bool,
) -> ModelError {
    match error {
        ModelError::RateLimited {
            retry_after_secs,
            message,
        } => ModelError::RateLimited {
            retry_after_secs: match diagnosis.reset_secs {
                Some(reset) if !has_header_hint && reset > 0 => reset,
                _ => retry_after_secs,
            },
            message: match &diagnosis.summary {
                Some(summary) => format!("{message} [{summary}]"),
                None => message,
            },
        },
        other => other,
    }
}

impl AnthropicMessagesProvider {
    /// Sendet **einen** Versuch mit dem durch `credential_idx` gewählten
    /// Credential (siehe [`Self::request_target`]). Der eigentliche Körper
    /// von [`ModelProvider::respond`] vor Einführung des Credential-Pools —
    /// unverändert bis auf die Credential-/URL-Auswahl und die explizite
    /// 401/403-Unterscheidung, damit [`ModelProvider::respond`] denselben
    /// Versuch mit einem anderen Pool-Eintrag wiederholen kann.
    ///
    /// # Errors
    /// Siehe [`ModelProvider::respond`]; zusätzlich [`ModelError::Auth`] bei
    /// HTTP 401/403 (zuvor Teil von [`ModelError::RequestFailed`] — die
    /// Unterscheidung ist nötig, damit `credential_pool::should_failover`
    /// einen ungültigen/entzogenen Schlüssel erkennen kann). Fehlerstatus und
    /// Transportfehler werden wie im OpenAI-kompatiblen Pfad klassifiziert
    /// (siehe [`anthropic_error_for_status`] bzw.
    /// [`crate::error::model_error_for_transport`]): 429 → `RateLimited`,
    /// 408/5xx/529 und Verbindungsfehler → `Transient`, Zeitüberschreitung →
    /// `Timeout` — alle vom `RetryingProvider` wiederholbar.
    async fn respond_once(
        &self,
        mut request: ModelRequest,
        credential_idx: Option<usize>,
    ) -> Result<ModelResponse, ModelError> {
        let (credential, messages_url) = self.request_target(credential_idx);
        let model = self.selected_model(&request)?.to_owned();
        let model = model.as_str();
        let strategy =
            crate::cache_strategy::resolve_cache_strategy(&self.provider_id, model, None);
        // Extends only this attempt's request: a failover may go to another
        // host. The reply is decoded with the same extended tool names.
        let discovery = if supports_deferred_tools(model, &messages_url) {
            load_discovered_tools(&mut request)
        } else {
            Discovery::default()
        };
        let mut wire = build_messages_body_for(model, self.max_tokens, &request, &discovery);
        let policy =
            crate::replay_bounds::ReplayPolicy::for_model(&self.strict_replay_models, model);
        // Signed thinking is bound to the undecorated content, so restore it
        // before the cache markers, which turn `system` into an array.
        let sent = self.restore_thinking(&messages_url, model, &request, &mut wire, policy)?;
        let binding_controls =
            configure_thinking_binding(&mut wire, &messages_url, sent.replayed_thinking, policy);
        crate::cache_strategy::apply_messages_cache_control(&mut wire, strategy);
        let stream_sink = request
            .stream
            .as_ref()
            .filter(|_| self.stream_policy.enabled(model));
        if stream_sink.is_some() {
            wire["stream"] = Value::Bool(true);
        }
        tracing::debug!(
            model,
            strategy = strategy.label(),
            "sending anthropic messages request"
        );

        let mut builder = self
            .client
            .post(&messages_url)
            .header("content-type", "application/json")
            .header("anthropic-version", ANTHROPIC_VERSION);

        // Optionaler Passthrough zusätzlicher Header (z. B. für Cloudflare AI
        // Gateway: `cf-aig-authorization: Bearer …`). Format aus der Env-Var
        // `ANTHROPIC_CUSTOM_HEADERS` — kompatibel mit Anthropic's offiziellem
        // Claude-Code-Client. Mehrere Header via `,` getrennt.
        let custom_headers = if let Some(headers) = &self.configured_headers {
            Some(
                headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect::<Vec<_>>(),
            )
        } else if super::endpoint_is_official_host(&messages_url, ANTHROPIC_API_HOST) {
            anthropic_custom_headers()?
        } else {
            None
        };

        builder = apply_anthropic_credential(builder, credential)?;
        builder = apply_custom_headers(
            builder,
            custom_headers.unwrap_or_default(),
            binding_controls,
        );

        // Eingabe-Schätzung nur berechnen, wenn Budgets oder der Header-Pacer
        // sie tatsächlich brauchen (Serialisierung des Wire-Bodys).
        let estimated_input = if self.budgets.is_empty() && !self.rate_limiter.is_enabled() {
            0
        } else {
            crate::budget::estimate_wire_tokens(&wire)
        };
        // Client-seitige RPM/TPM-Budgets (siehe [`crate::budget`]) und
        // Header-Pacing zuerst: eine Wartepause darf keinen
        // Nebenläufigkeits-Slot belegen, sonst blockiert ein wartender Request
        // andere, die sofort senden dürften. Fail-fast, wenn schon die
        // Eingabe-Schätzung ein Minutenlimit sprengt. Der Budget-Permit lebt
        // bis zum Abgleich mit der tatsächlichen Nutzung unten.
        let budget_permit = if self.budgets.is_empty() {
            crate::budget::BudgetPermit::empty()
        } else {
            let max_output = wire
                .get("max_tokens")
                .and_then(Value::as_u64)
                .unwrap_or_else(|| u64::from(self.max_tokens));
            self.budgets
                .acquire(model, estimated_input, max_output)
                .await?
        };
        self.rate_limiter
            .wait_for_slot_with_estimate(estimated_input)
            .await
            .map_err(crate::rate_budget_error)?;
        // Laufende 429-Abkühlphase dieses Providers (UIA und Kinder teilen
        // sich die Instanz) abwarten, bevor ein Slot belegt wird.
        self.rate_limiter.wait_for_cooldown().await;
        // Hartes Nebenläufigkeits-Limit (siehe [`Self::concurrency_limiter`]):
        // blockiert, bis ein Slot frei wird, statt fehlzuschlagen. Der Guard
        // bleibt bis zum Ende dieser Funktion (also bis der Response-Body
        // vollständig gelesen ist) im Scope, damit die Grenze wirklich in
        // Flug befindliche Requests zählt — gleiches Muster wie
        // `OpenAiResponsesProvider::respond_once`.
        let _concurrency_permit = match &self.concurrency_limiter {
            Some(limiter) => Some(limiter.acquire().await.map_err(|_| {
                ModelError::RequestFailed(
                    "internal error: provider concurrency semaphore was closed".to_owned(),
                )
            })?),
            None => None,
        };
        // Transportfehler laufen über dieselbe Klassifikation wie der
        // OpenAI-kompatible Pfad: Timeout → `Timeout`, Verbindungs-/Sendefehler
        // → `Transient` (beide vom `RetryingProvider` wiederholbar).
        // Runde 7, Teil L4: gestreamt begrenzt `request_timeout` nur die
        // Wartezeit bis zu den Headern (siehe `send_with_timeout`).
        let response = crate::send_with_timeout(
            builder.json(&wire),
            self.request_timeout,
            stream_sink.is_some(),
            self.exact_admission.as_ref(),
        )
        .await?;

        self.rate_limiter.observe_headers(response.headers());
        let status = response.status();
        let retry_after_header = super::header_string(response.headers(), "retry-after");
        let retry_after_ms_header = super::header_string(response.headers(), "retry-after-ms");
        let request_id = super::provider_request_id(response.headers());
        let rate_limit_diagnosis = (status.as_u16() == 429).then(|| {
            let now_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |elapsed| elapsed.as_secs_f64());
            anthropic_rate_limit_diagnosis(response.headers(), now_epoch)
        });
        if status.is_success()
            && let Some(sink) = stream_sink
        {
            let mut accumulator = crate::sse::AnthropicStreamAccumulator::default();
            let body_read =
                crate::sse::read_sse(response, Some(self.stream_idle_timeout), |frame| {
                    accumulator.push(&frame, Some(sink))
                })
                .await;
            let outcome = match body_read {
                Ok(()) => accumulator.finish()?,
                // No automatic transport retry after a prefix was displayed.
                Err(ModelError::Truncated { .. } | ModelError::Timeout { .. })
                    if accumulator.has_confirmed_end_or_text() =>
                {
                    accumulator.finish_after_transport_error()?
                }
                Err(error) => return Err(error),
            };
            let value = match outcome {
                crate::sse::NativeStreamOutcome::Completed(body) => body,
                crate::sse::NativeStreamOutcome::Interrupted(partial) => {
                    budget_permit.reconcile(&partial.usage);
                    return Ok(partial); // Never write an unconfirmed turn into replay.
                }
            };
            let response = self.interpret_body(&request, model, &value)?;
            if !matches!(response.stop, StopReason::Refusal { .. }) {
                crate::replay_bounds::remember_or_warn(
                    "anthropic",
                    model,
                    self.thinking_replay.remember(
                        &self.provider_id,
                        &messages_url,
                        model,
                        &sent,
                        &response,
                        &value,
                    ),
                );
            }
            budget_permit.reconcile(&response.usage);
            return Ok(response);
        }
        let body = response
            .text()
            .await
            .map_err(|error| crate::error::model_error_for_transport(error, true))?;

        if !status.is_success() {
            if status.as_u16() == 429 {
                // W6b — UIA-Sichtbarkeit: zählt jede beobachtete 429-Antwort
                // dieses Providers (siehe
                // `rate_limiter::ProviderRateLimiter::record_rate_limited`).
                self.rate_limiter.record_rate_limited();
                // Sperrt alle Budget-Buckets dieses Requests (auch für bereits
                // Wartende) für die `Retry-After`-Dauer.
                let hint = crate::error::retry_after_hint(
                    retry_after_header.as_deref(),
                    retry_after_ms_header.as_deref(),
                    &body,
                );
                self.budgets.penalize(model, hint.map(Duration::from_secs));
                // Gemeinsame Abkühlphase für alle Requests dieses Providers,
                // unabhängig davon, ob dieses 429 unten als `RateLimited`
                // oder `QuotaExceeded` klassifiziert wird (siehe
                // `crate::error::model_error_for_status`) — mirrort die
                // Reihenfolge des OpenAI-kompatiblen Pfads
                // (`lib.rs::respond`), der denselben Aufruf ebenfalls vor der
                // Klassifikation und unabhängig von ihr ausführt.
                if let Some(secs) = hint {
                    self.rate_limiter
                        .note_rate_limit_cooldown(Duration::from_secs(secs));
                }
            }
            let mut error = anthropic_error_for_status(
                status.as_u16(),
                request_id.as_deref(),
                retry_after_header.as_deref(),
                retry_after_ms_header.as_deref(),
                &body,
            );
            if let Some(diagnosis) = &rate_limit_diagnosis {
                let has_header_hint =
                    retry_after_header.is_some() || retry_after_ms_header.is_some();
                error = apply_rate_limit_diagnosis(error, diagnosis, has_header_hint);
            }
            if let ModelError::RateLimited {
                retry_after_secs, ..
            } = &error
            {
                // Verlängert die oben bereits gesetzte Abkühlphase ggf. auf
                // den durch die Header-Diagnose verfeinerten Wert (siehe
                // `apply_rate_limit_diagnosis`); `note_rate_limit_cooldown`
                // verkürzt eine laufende Abkühlphase nie, dieser Aufruf kann
                // sie also nur verlängern, niemals unter den obigen Wert
                // absenken.
                self.rate_limiter
                    .note_rate_limit_cooldown(Duration::from_secs(*retry_after_secs));
            }
            tracing::debug!(
                status = status.as_u16(),
                retryable = error.is_retryable(),
                "anthropic provider returned an error status"
            );
            return Err(error);
        }

        let value: Value = serde_json::from_str(&body)?;
        let response = self.interpret_body(&request, model, &value)?;
        if !matches!(response.stop, StopReason::Refusal { .. }) {
            crate::replay_bounds::remember_or_warn(
                "anthropic",
                model,
                self.thinking_replay.remember(
                    &self.provider_id,
                    &messages_url,
                    model,
                    &sent,
                    &response,
                    &value,
                ),
            );
        }
        budget_permit.reconcile(&response.usage);
        Ok(response)
    }

    /// Stellt signierte Thinking-Runden in `wire` wieder her
    /// ([`crate::anthropic_replay::AnthropicReplayCache::apply`]).
    ///
    /// # Description
    /// Außerhalb des Präfixes, an das die API Thinking bindet, steht nur eine
    /// Definition mit `defer_loading`, auf die nichts verweist. Sobald ein
    /// `tool_reference` sie nennt, gehört sie zum geprüften Verlauf.
    ///
    /// harw trennt die nachgeladenen Definitionen für den eigenen Vergleich
    /// trotzdem ab und hängt sie danach unverändert wieder an: Ihre Menge
    /// wächst mit jeder Discovery, während `tools` gleich bleiben muss. Die
    /// `tool_reference`-Blöcke werden als Nachrichteninhalt verglichen, und
    /// dieselbe Definition hat immer dieselben Bytes
    /// ([`load_discovered_tools`]). Hat sich eine Definition inhaltlich
    /// geändert, fällt das hier nicht auf; das deckt
    /// [`configure_thinking_binding`] auf Seiten der API ab.
    fn restore_thinking<'a>(
        &self,
        endpoint: &str,
        model: &str,
        request: &'a ModelRequest,
        wire: &mut Value,
        policy: crate::replay_bounds::ReplayPolicy,
    ) -> Result<crate::anthropic_replay::SentRequest<'a>, ModelError> {
        let mut deferred: Vec<Value> = Vec::new();
        if let Some(tools) = wire.get_mut("tools").and_then(Value::as_array_mut) {
            let (loaded, offered): (Vec<Value>, Vec<Value>) = std::mem::take(tools)
                .into_iter()
                .partition(crate::cache_strategy::is_deferred_tool);
            *tools = offered;
            deferred = loaded;
        }
        let sent = self.thinking_replay.apply(
            &self.provider_id,
            endpoint,
            model,
            request,
            wire,
            policy,
        )?;
        if let Some(tools) = wire.get_mut("tools").and_then(Value::as_array_mut) {
            tools.extend(deferred);
        }
        Ok(sent)
    }

    /// Projiziert einen (ggf. aus SSE rekonstruierten) Messages-Body auf eine
    /// [`ModelResponse`].
    fn interpret_body(
        &self,
        request: &ModelRequest,
        model: &str,
        value: &Value,
    ) -> Result<ModelResponse, ModelError> {
        let text = extract_anthropic_text(value);
        let stop = extract_anthropic_stop_reason(value);
        if matches!(stop, StopReason::Refusal { .. }) {
            return Ok(ModelResponse {
                message: text,
                usage: extract_anthropic_usage(value),
                stop,
                ..ModelResponse::default()
            });
        }
        let names = ToolNameCodec::for_request(request);
        let tool_calls = extract_anthropic_tool_calls(value)
            .map_err(|_| {
                ModelError::RequestFailed(
                    "Anthropic response contained a tool-use block with invalid input".to_owned(),
                )
            })?
            .into_iter()
            .map(|call| ToolCall {
                name: ToolName::new(names.decode(call.name.as_str())),
                ..call
            })
            .collect::<Vec<_>>();
        // An explicit output limit is meaningful even if the entire budget
        // was consumed by reasoning and no assistant text was emitted.
        if text.is_none() && tool_calls.is_empty() && stop != StopReason::MaxTokens {
            return Err(ModelError::EmptyResponse);
        }

        Ok(ModelResponse {
            message: text,
            tool_calls,
            usage: extract_anthropic_usage(value),
            stop,
            reasoning: extract_anthropic_reasoning(value, model),
        })
    }
}

impl ModelProvider for AnthropicMessagesProvider {
    /// Sendet einen Modell-Request an diesen Provider und liefert die Antwort.
    ///
    /// # Description
    /// Delegiert an [`Self::respond_once`]. Ist [`Self::credential_pool`]
    /// gesetzt, wird zuerst dessen bevorzugter, nicht abkühlender Eintrag
    /// gewählt. Schlägt dieser Versuch mit `credential_pool::should_failover`
    /// fehl (401/403 oder Kontingent-Erschöpfung) **und** hat der Pool mehr
    /// als einen Eintrag, wird der verwendete Eintrag bounded (siehe
    /// `credential_pool::DEFAULT_COOLDOWN`) abgekühlt und derselbe Request
    /// **genau einmal** mit dem nächsten nicht abkühlenden Eintrag
    /// wiederholt — nie öfter. Ohne Pool bleibt das Verhalten unverändert:
    /// ein einziger Versuch mit `self.credential`.
    fn respond<'a>(&'a self, request: ModelRequest) -> ModelFuture<'a> {
        Box::pin(async move {
            let Some(pool) = self.credential_pool.as_ref() else {
                return self.respond_once(request, None).await;
            };
            let primary_idx = pool.select(None);
            match self.respond_once(request.clone(), primary_idx).await {
                Ok(response) => Ok(response),
                Err(error) => {
                    if pool.len() <= 1 || !crate::credential_pool::should_failover(&error) {
                        return Err(error);
                    }
                    let Some(used_idx) = primary_idx else {
                        return Err(error);
                    };
                    pool.mark_cooldown(used_idx);
                    tracing::warn!(
                        provider = %self.provider_id,
                        credential_index = used_idx,
                        named_entry = !pool.entry(used_idx).label.is_empty(),
                        "credential_pool.entry_cooldown"
                    );
                    match pool.select(Some(used_idx)) {
                        Some(next_idx) => {
                            tracing::info!(
                                provider = %self.provider_id,
                                credential_index = next_idx,
                                "credential_pool.failover_retry"
                            );
                            self.respond_once(request, Some(next_idx)).await
                        }
                        None => Err(error),
                    }
                }
            }
        })
    }

    /// Maximum aus Header-Pacing/429-Abkühlphase
    /// ([`crate::rate_limiter::ProviderRateLimiter::status_wait`]) und der
    /// Vorschau der konfigurierten TPM/RPM-Budgets; `None` ohne Wartezeit.
    /// Seiteneffektfrei.
    fn pacing_wait(&self) -> Option<Duration> {
        match (self.rate_limiter.status_wait(), self.budgets.preview_wait()) {
            (Some(limiter), Some(budget)) => Some(limiter.max(budget)),
            (limiter, budget) => limiter.or(budget),
        }
    }
}

impl crate::ProviderLoadControl for AnthropicMessagesProvider {
    /// Siehe [`Self::load_status`].
    fn provider_status(&self) -> crate::ProviderLoadStatus {
        self.load_status()
    }

    /// Siehe [`crate::DynamicConcurrencyLimiter::set_target`]: wirkt sofort
    /// beim Wachsen, lazy beim Schrumpfen. `false`, wenn dieser Provider
    /// ohne [`Self::configure_concurrency`] gebaut wurde.
    fn set_max_concurrency(&self, target: Option<usize>) -> bool {
        match &self.concurrency_limiter {
            Some(limiter) => {
                limiter.set_target(target);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_tools::CONTEXT_LOAD_TOOL_NAME;

    fn request_with_ids(model_id: Option<&str>, provider_id: Option<&str>) -> ModelRequest {
        ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history: harw_core::ConversationHistory::new(),
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: model_id.map(Into::into),
            provider_id: provider_id.map(Into::into),
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        }
    }

    fn test_provider() -> TestResult<AnthropicMessagesProvider> {
        AnthropicMessagesProvider::new(
            "https://example.test/v1/messages",
            "configured-model",
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))
    }

    #[test]
    fn test_parse_anthropic_custom_headers_accepts_gateway_headers() -> TestResult {
        let headers = parse_anthropic_custom_headers(
            "cf-aig-authorization: Bearer gateway-token, cf-aig-metadata: tenant=test",
        )
        .map_err(ctx("valid gateway headers"))?;

        assert_eq!(headers.len(), 2);
        assert!(headers.iter().all(|(_, value)| value.is_sensitive()));
        assert!(parse_anthropic_custom_headers("Host: other.example").is_err());
        assert_eq!(headers[0].0.as_str(), "cf-aig-authorization");
        assert_eq!(
            headers[0].1.to_str().map_err(ctx("header value to_str"))?,
            "Bearer gateway-token"
        );
        assert_eq!(headers[1].0.as_str(), "cf-aig-metadata");
        assert_eq!(
            headers[1].1.to_str().map_err(ctx("header value to_str"))?,
            "tenant=test"
        );
        Ok(())
    }

    #[test]
    fn test_parse_anthropic_custom_headers_rejects_malformed_entry_redacted() -> TestResult {
        let Err(error) = parse_anthropic_custom_headers("cf-aig-authorization") else {
            return Err(TestError::Unexpected(
                "malformed header entry must be rejected".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            ModelError::RequestFailed(message)
                if message == INVALID_CUSTOM_HEADERS_ERROR
        ));
        Ok(())
    }

    #[test]
    fn test_parse_anthropic_custom_headers_rejects_crlf_injection_without_echoing_value()
    -> TestResult {
        let malicious_value = "Bearer gateway-token\r\nX-Injected: true";
        let Err(error) =
            parse_anthropic_custom_headers(&format!("cf-aig-authorization: {malicious_value}"))
        else {
            return Err(TestError::Unexpected(
                "CRLF-injected header entry must be rejected".to_owned(),
            ));
        };

        assert!(matches!(
            error,
            ModelError::RequestFailed(message)
                if message == INVALID_CUSTOM_HEADERS_ERROR
                    && !message.contains("gateway-token")
                    && !message.contains("X-Injected")
        ));
        Ok(())
    }

    #[test]
    fn test_selected_model_uses_requested_model_for_compatible_provider() -> TestResult {
        let provider = test_provider()?;
        let request = request_with_ids(Some("requested-model"), Some("anthropic"));

        assert_eq!(
            provider
                .selected_model(&request)
                .map_err(ctx("selected_model"))?,
            "requested-model"
        );
        Ok(())
    }

    #[test]
    fn test_provider_uses_default_bounded_request_timeout() -> TestResult {
        let provider = test_provider()?;

        assert_eq!(
            provider.request_timeout,
            super::super::DEFAULT_REQUEST_TIMEOUT
        );
        Ok(())
    }

    #[test]
    fn test_selected_model_preserves_configured_default_for_empty_identifiers() -> TestResult {
        let provider = test_provider()?;
        let request = request_with_ids(Some(""), Some(""));

        assert_eq!(
            provider
                .selected_model(&request)
                .map_err(ctx("selected_model"))?,
            "configured-model"
        );
        Ok(())
    }

    #[test]
    fn test_selected_model_rejects_provider_mismatch() -> TestResult {
        let provider = test_provider()?;
        let request = request_with_ids(Some("requested-model"), Some("openai"));

        assert!(matches!(
            provider.selected_model(&request),
            Err(ModelError::RequestFailed(message))
                if message.contains("openai") && message.contains("anthropic")
        ));
        Ok(())
    }

    #[test]
    fn test_anthropic_messages_url_foundry_trailing_slash() {
        assert_eq!(
            anthropic_messages_url("https://x.services.ai.azure.com/anthropic/"),
            "https://x.services.ai.azure.com/anthropic/v1/messages"
        );
    }

    #[test]
    fn test_anthropic_messages_url_strips_existing_v1() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_anthropic_messages_url_plain_root() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_anthropic_messages_url_multiple_trailing_slashes() {
        assert_eq!(
            anthropic_messages_url("https://api.anthropic.com/v1///"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn test_build_messages_body_shape() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("Hi there");
        let request = ModelRequest {
            stream: None,
            system_prompt: "You are terse.".to_owned(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("claude-sonnet-5", 1024, &request);
        assert_eq!(
            body.get("model").and_then(Value::as_str),
            Some("claude-sonnet-5")
        );
        assert_eq!(body.get("max_tokens").and_then(Value::as_u64), Some(1024));
        assert_eq!(
            body.get("system").and_then(Value::as_str),
            Some("You are terse.")
        );
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages array"))?;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("user")
        );
        assert_eq!(
            messages[0].get("content").and_then(Value::as_str),
            Some("Hi there")
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_omits_empty_system() {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("Only user");
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        assert!(body.get("system").is_none());
    }

    #[test]
    fn test_build_messages_body_with_reasoning_effort_sets_thinking_and_output_config() {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("Hi there");
        let request = ModelRequest {
            stream: None,
            system_prompt: "You are terse.".to_owned(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: Some(harw_types::ReasoningEffort::High),
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("claude-opus-4-8", 1024, &request);
        assert_eq!(body["thinking"]["type"].as_str(), Some("adaptive"));
        assert_eq!(body["output_config"]["effort"].as_str(), Some("high"));
    }

    #[test]
    fn test_build_messages_body_omits_reasoning_for_unsupported_model() {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("Hi there");
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: Some(harw_types::ReasoningEffort::High),
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("anthropic-deployment-alias", 1024, &request);

        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn test_build_messages_body_without_reasoning_effort_omits_thinking_and_output_config() {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("Hi there");
        let request = ModelRequest {
            stream: None,
            system_prompt: "You are terse.".to_owned(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("claude-opus-4-8", 1024, &request);
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    /// Baut eine [`ModelRequest`] mit gegebenem `reasoning_effort`, sonst
    /// minimalem Inhalt — Hilfsfunktion für die Capability-Wiring-Tests unten.
    fn request_with_effort(effort: Option<harw_types::ReasoningEffort>) -> ModelRequest {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: effort,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        }
    }

    #[test]
    fn test_build_messages_body_known_model_with_thinking_gets_field_and_clamped_max_tokens() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::High));

        // claude-opus-5 unterstützt adaptive thinking + effort und erlaubt
        // höchstens 128k Ausgabe-Tokens (siehe anthropic_caps::MODELS).
        let body = build_messages_body("claude-opus-5", 500_000, &request);

        assert_eq!(body["thinking"]["type"].as_str(), Some("adaptive"));
        assert_eq!(body["output_config"]["effort"].as_str(), Some("high"));
        assert_eq!(
            body.get("max_tokens").and_then(Value::as_u64),
            Some(128_000)
        );
    }

    #[test]
    fn test_build_messages_body_opus_5_5_and_fable_5_1_use_adaptive_effort_without_budget() {
        // Opus 5.5 und Fable 5.1: adaptive thinking (immer an) + effort,
        // kein Legacy-`budget_tokens`, Ausgabe auf 128k geklemmt.
        let request = request_with_effort(Some(harw_types::ReasoningEffort::Xhigh));
        for model in ["claude-opus-5-5", "claude-fable-5-1"] {
            let body = build_messages_body(model, 500_000, &request);
            assert_eq!(
                body["thinking"]["type"].as_str(),
                Some("adaptive"),
                "{model}"
            );
            assert!(body["thinking"].get("budget_tokens").is_none(), "{model}");
            assert_eq!(
                body["output_config"]["effort"].as_str(),
                Some("xhigh"),
                "{model}"
            );
            assert_eq!(
                body.get("max_tokens").and_then(Value::as_u64),
                Some(128_000),
                "{model}"
            );
        }
    }

    #[test]
    fn test_build_messages_body_model_without_thinking_support_omits_thinking_field() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::High));

        // claude-sonnet-4-5-20250929 kennt nur den Legacy-Modus (ExtendedOnly)
        // und akzeptiert `output_config.effort` gar nicht (caps.effort == false).
        let body = build_messages_body("claude-sonnet-4-5-20250929", 1024, &request);

        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
    }

    #[test]
    fn test_build_messages_body_extended_only_model_can_still_get_effort_without_thinking() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::High));

        // claude-opus-4-5-20251101 ist ExtendedOnly (kein adaptive-thinking),
        // akzeptiert laut Tabelle aber `output_config.effort` unabhängig davon.
        let body = build_messages_body("claude-opus-4-5-20251101", 1024, &request);

        assert!(body.get("thinking").is_none());
        assert_eq!(body["output_config"]["effort"].as_str(), Some("high"));
    }

    #[test]
    fn test_build_messages_body_unknown_model_uses_conservative_fallback() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::High));

        let body = build_messages_body("totally-unknown-deployment", 900_000, &request);

        // Fail closed: keine Reasoning-Felder für unbekannte Modelle.
        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        // Kein Modell-Limit bekannt → max_tokens bleibt unangetastet.
        assert_eq!(
            body.get("max_tokens").and_then(Value::as_u64),
            Some(900_000)
        );
    }

    #[test]
    fn test_extract_anthropic_text_joins_blocks() {
        let body = serde_json::json!({
            "content": [
                { "type": "thinking", "text": "ignore" },
                { "type": "text", "text": "Hello, " },
                { "type": "text", "text": "world" }
            ]
        });
        assert_eq!(
            extract_anthropic_text(&body).as_deref(),
            Some("Hello, world")
        );
    }

    #[test]
    fn test_extract_anthropic_text_none_when_empty() {
        let body = serde_json::json!({ "content": [] });
        assert_eq!(extract_anthropic_text(&body), None);
    }

    #[test]
    fn test_extract_anthropic_usage_full_object() {
        let body = serde_json::json!({
            "usage": {
                "input_tokens": 123,
                "output_tokens": 456,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 78
            }
        });
        let usage = extract_anthropic_usage(&body);
        assert_eq!(usage.input_tokens, 123);
        assert_eq!(usage.output_tokens, 456);
        assert_eq!(usage.cached_tokens, Some(78));
        assert_eq!(usage.reasoning_tokens, None);
    }

    #[test]
    fn test_extract_anthropic_usage_missing_object_defaults() {
        let body = serde_json::json!({ "content": [] });
        // Anthropic meldet Cache-Tokens stets getrennt von `input_tokens`;
        // die Semantik-Markierung bleibt auch ohne `usage`-Objekt gesetzt.
        assert_eq!(
            extract_anthropic_usage(&body),
            TokenUsage {
                cache_separate: true,
                ..TokenUsage::default()
            }
        );
    }

    fn sample_tool_spec() -> ToolSpec {
        ToolSpec::Function(harw_tools::FunctionToolSpec {
            name: ToolName::new("get_weather"),
            description: "Get the current weather".to_owned(),
            parameters: harw_tools::JsonSchema {
                schema_type: Some(harw_tools::JsonSchemaType::Object),
                ..Default::default()
            },
            strict: false,
        })
    }

    #[test]
    fn test_build_messages_body_includes_tools_when_present() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("weather?");
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: vec![sample_tool_spec()],
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("claude-sonnet-5", 256, &request);
        let tools = body
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("tools array"))?;
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].get("name").and_then(Value::as_str),
            Some("get_weather")
        );
        assert_eq!(
            tools[0].get("description").and_then(Value::as_str),
            Some("Get the current weather")
        );
        assert_eq!(
            tools[0]
                .get("input_schema")
                .and_then(|s| s.get("type"))
                .and_then(Value::as_str),
            Some("object")
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_sanitizes_dotted_tool_name_in_tools_and_history() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        let call_id =
            harw_types::ToolCallId::try_from_str("call-1").map_err(ctx("valid call id"))?;
        history.push_tool_call(call_id, "fs.read", serde_json::json!({"path": "/tmp"}));
        let dotted_tool = ToolSpec::Function(harw_tools::FunctionToolSpec {
            name: ToolName::new("fs.read"),
            description: "Reads a file".to_owned(),
            parameters: harw_tools::JsonSchema {
                schema_type: Some(harw_tools::JsonSchemaType::Object),
                ..Default::default()
            },
            strict: false,
        });
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: vec![dotted_tool],
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };

        let body = build_messages_body("claude-sonnet-5", 256, &request);

        let tools = body
            .get("tools")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("tools array"))?;
        assert_eq!(
            tools[0].get("name").and_then(Value::as_str),
            Some("fs_read")
        );

        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages array"))?;
        let tool_use_block = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .ok_or(TestError::Missing("tool_use content block"))?;
        assert_eq!(
            tool_use_block.get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        assert_eq!(
            tool_use_block.get("name").and_then(Value::as_str),
            Some("fs_read")
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_omits_tools_when_empty() {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        assert!(body.get("tools").is_none());
    }

    #[test]
    fn test_build_messages_body_maps_tool_call_to_tool_use_block() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_1"),
            "get_weather",
            serde_json::json!({"location": "Paris"}),
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        let content = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(
            content[0].get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        assert_eq!(content[0].get("id").and_then(Value::as_str), Some("call_1"));
        assert_eq!(
            content[0].get("name").and_then(Value::as_str),
            Some("get_weather")
        );
        assert_eq!(
            content[0]
                .get("input")
                .and_then(|i| i.get("location"))
                .and_then(Value::as_str),
            Some("Paris")
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_maps_tool_result_ok_to_tool_result_block() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_1"),
            ToolCallResult::success(serde_json::json!({"temp": 20})),
            5,
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("user")
        );
        let content = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(
            content[0].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            content[0].get("tool_use_id").and_then(Value::as_str),
            Some("call_1")
        );
        assert!(content[0].get("is_error").is_none());
        Ok(())
    }

    #[test]
    fn test_build_messages_body_maps_tool_result_err_sets_is_error() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_1"),
            ToolCallResult::error("boom"),
            5,
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;
        let content = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        // Untrusted (Default von `push_tool_result`) ⇒ Trust-Hülle um die
        // Fehlermeldung (gemeinsamer Renderer, W3 C-PROTO).
        let rendered = content[0]
            .get("content")
            .and_then(Value::as_str)
            .ok_or(TestError::Missing("tool_result content"))?;
        assert!(rendered.starts_with(harw_core::envelope::UNTRUSTED_BEGIN_PREFIX));
        assert!(rendered.contains("status=error"));
        assert!(rendered.contains("| boom"));
        assert_eq!(
            content[0].get("is_error").and_then(Value::as_bool),
            Some(true)
        );
        Ok(())
    }

    fn request_with_history(history: harw_core::ConversationHistory) -> ModelRequest {
        ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        }
    }

    fn body_messages(body: &Value) -> TestResult<&[Value]> {
        body.get("messages")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or(TestError::Missing("messages"))
    }

    #[test]
    fn data_block_none_adds_nothing() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        let request = request_with_history(history);
        let body = build_messages_body("m", 256, &request);
        let messages = body_messages(&body)?;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].get("content").and_then(Value::as_str),
            Some("hi")
        );
        Ok(())
    }

    #[test]
    fn data_block_whitespace_only_adds_nothing() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        let mut request = request_with_history(history);
        request.data_block = Some(" \n\t ".to_owned());
        let body = build_messages_body("m", 256, &request);
        let messages = body_messages(&body)?;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].get("content").and_then(Value::as_str),
            Some("hi")
        );
        Ok(())
    }

    #[test]
    fn data_block_after_tool_result_joins_same_user_message() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_1"),
            ToolCallResult::success(serde_json::json!({"temp": 20})),
            5,
        );
        let mut request = request_with_history(history);
        request.data_block = Some("DATA-BLOCK".to_owned());
        let body = build_messages_body("m", 256, &request);
        let messages = body_messages(&body)?;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("user")
        );
        let content = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(content.len(), 2);
        assert_eq!(
            content[0].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(content[1].get("type").and_then(Value::as_str), Some("text"));
        assert_eq!(
            content[1].get("text").and_then(Value::as_str),
            Some("DATA-BLOCK")
        );
        Ok(())
    }

    #[test]
    fn data_block_after_assistant_text_opens_new_user_message() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        history.push_assistant_text("hello", None);
        let mut request = request_with_history(history);
        request.data_block = Some("DATA-BLOCK".to_owned());
        let body = build_messages_body("m", 256, &request);
        let messages = body_messages(&body)?;
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            messages[2].get("role").and_then(Value::as_str),
            Some("user")
        );
        let content = messages[2]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(content.len(), 1);
        assert_eq!(content[0].get("type").and_then(Value::as_str), Some("text"));
        assert_eq!(
            content[0].get("text").and_then(Value::as_str),
            Some("DATA-BLOCK")
        );
        Ok(())
    }

    #[test]
    fn data_block_text_is_not_duplicated_into_system() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("hi");
        let mut request = request_with_history(history);
        request.system_prompt = "SYS".to_owned();
        request.data_block = Some("DATA-BLOCK".to_owned());
        let body = build_messages_body("m", 256, &request);
        assert_eq!(body.get("system").and_then(Value::as_str), Some("SYS"));
        let occurrences = body.to_string().matches("DATA-BLOCK").count();
        assert_eq!(occurrences, 1);
        Ok(())
    }

    fn first_tool_result_content(body: &Value) -> TestResult<String> {
        body.get("messages")
            .and_then(Value::as_array)
            .and_then(|messages| messages.first())
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
            .and_then(|blocks| blocks.first())
            .and_then(|block| block.get("content"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or(TestError::Missing("tool_result content"))
    }

    #[test]
    fn test_build_messages_body_caps_tool_result_at_default_budget() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_big"),
            ToolCallResult::success(Value::String("x".repeat(200 * 1024))),
            5,
        );
        let body = build_messages_body("m", 256, &request_with_history(history));
        let content = first_tool_result_content(&body)?;
        assert!(content.len() <= DEFAULT_TOOL_RESULT_MAX_BYTES);
        assert!(content.contains("[truncated: showing"));
        assert!(content.contains(harw_core::envelope::UNTRUSTED_END_PREFIX));
        Ok(())
    }

    #[test]
    fn test_build_messages_body_caps_tool_result_at_request_hint() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_big"),
            ToolCallResult::success(Value::String("y".repeat(16 * 1024))),
            5,
        );
        let request = request_with_history(history).with_tool_result_max_bytes(Some(2_048));
        let body = build_messages_body("m", 256, &request);
        let content = first_tool_result_content(&body)?;
        assert!(content.len() <= 2_048);
        assert!(content.contains("[truncated: showing"));
        Ok(())
    }

    #[test]
    fn test_build_messages_body_small_tool_result_is_not_truncated() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_small"),
            ToolCallResult::success(serde_json::json!({"temp": 20})),
            5,
        );
        let body = build_messages_body("m", 256, &request_with_history(history));
        let content = first_tool_result_content(&body)?;
        assert!(content.contains(r#"| {"temp":20}"#));
        assert!(!content.contains("[truncated:"));
        Ok(())
    }

    #[test]
    fn test_build_messages_body_honors_request_max_output_tokens() {
        let request = request_with_history(harw_core::ConversationHistory::new())
            .with_max_output_tokens(Some(2_000));
        let body = build_messages_body("totally-unknown-deployment", DEFAULT_MAX_TOKENS, &request);
        assert_eq!(body.get("max_tokens").and_then(Value::as_u64), Some(2_000));
    }

    #[test]
    fn test_build_messages_body_request_max_output_tokens_is_clamped_by_caps() {
        let request = request_with_history(harw_core::ConversationHistory::new())
            .with_max_output_tokens(Some(u32::MAX));
        let body = build_messages_body("claude-opus-5", DEFAULT_MAX_TOKENS, &request);
        let expected = crate::anthropic_caps::clamp_max_tokens("claude-opus-5", u32::MAX);
        assert!(
            expected < u32::MAX,
            "claude-opus-5 must have a known output cap"
        );
        assert_eq!(
            body.get("max_tokens").and_then(Value::as_u64),
            Some(u64::from(expected))
        );
    }

    #[test]
    fn thinking_reserve_respects_output_limits_on_anthropic_messages() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::Medium))
            .with_max_output_tokens(Some(136_192));
        for model in [
            "claude-mythos-5-2",
            "claude-fable-5-2",
            "claude-opus-5-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5-6",
            "claude-haiku-5-5",
        ] {
            let body = build_messages_body(model, DEFAULT_MAX_TOKENS, &request);
            assert_eq!(body["max_tokens"], 128_000, "{model}");
            assert_eq!(
                body["thinking"],
                serde_json::json!({"type": "adaptive"}),
                "{model}"
            );
            assert_eq!(
                body["output_config"],
                serde_json::json!({"effort": "medium"}),
                "{model}"
            );
        }
    }

    #[test]
    fn test_build_messages_body_zero_or_missing_max_output_uses_default() {
        for hint in [None, Some(0)] {
            let request = request_with_history(harw_core::ConversationHistory::new())
                .with_max_output_tokens(hint);
            let body =
                build_messages_body("totally-unknown-deployment", DEFAULT_MAX_TOKENS, &request);
            assert_eq!(
                body.get("max_tokens").and_then(Value::as_u64),
                Some(u64::from(DEFAULT_MAX_TOKENS)),
                "hint {hint:?}"
            );
        }
        assert_eq!(DEFAULT_MAX_TOKENS, 16_384);
    }

    #[test]
    fn anthropic_refusal_surfaces_without_text_and_sanitizes_structured_detail() -> TestResult {
        let body = serde_json::json!({
            "content": [{"type":"tool_use","id":"partial","name":"lookup","input":"{"}],
            "stop_reason":"refusal",
            "stop_details":{
                "type":"refusal",
                "explanation":format!("Policy\nreason.\u{202e}{}", "é".repeat(300)),
                "category":"not needed for the notice",
            },
        });
        let provider = test_provider()?;
        let response = provider
            .interpret_body(&request_with_ids(None, None), "fixture", &body)
            .map_err(ctx("a structured refusal may have no text"))?;
        let StopReason::Refusal {
            detail: Some(detail),
        } = response.stop
        else {
            return Err(TestError::Unexpected(
                "expected a structured refusal".into(),
            ));
        };
        assert!(response.tool_calls.is_empty());
        assert!(response.message.is_none());
        assert!(detail.starts_with("Policy reason."));
        assert!(!detail.contains('\u{202e}'));
        assert!(detail.chars().count() <= 240);

        let mut ordinary = body;
        ordinary["stop_reason"] = Value::String("max_tokens".into());
        assert_eq!(
            extract_anthropic_stop_reason(&ordinary),
            StopReason::MaxTokens
        );
        ordinary["stop_reason"] = Value::String("refusal".into());
        ordinary["stop_details"]["type"] = Value::String("not-a-refusal".into());
        assert_eq!(
            extract_anthropic_stop_reason(&ordinary),
            StopReason::Refusal { detail: None },
        );
        Ok(())
    }

    #[test]
    fn test_extract_anthropic_stop_reason_maps_context_window_exceeded() {
        let body = serde_json::json!({"stop_reason": "model_context_window_exceeded"});
        assert_eq!(
            extract_anthropic_stop_reason(&body),
            StopReason::ContextWindowExceeded
        );
        let other = serde_json::json!({"stop_reason": "something_new"});
        assert_eq!(
            extract_anthropic_stop_reason(&other),
            StopReason::Other("something_new".to_owned())
        );
    }

    #[test]
    fn test_build_messages_body_groups_parallel_tool_calls_and_results_alternate_roles()
    -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_a"),
            "get_weather",
            serde_json::json!({"location": "Paris"}),
        );
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_b"),
            "get_weather",
            serde_json::json!({"location": "Berlin"}),
        );
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_a"),
            ToolCallResult::success(serde_json::json!({"temp": 20})),
            5,
        );
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_b"),
            ToolCallResult::success(serde_json::json!({"temp": 15})),
            5,
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;

        // one grouped assistant message, one grouped user (tool_result) message.
        assert_eq!(messages.len(), 2);

        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        let assistant_content = messages[0]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("assistant content array"))?;
        assert_eq!(assistant_content.len(), 2);
        assert_eq!(
            assistant_content[0].get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        assert_eq!(
            assistant_content[0].get("id").and_then(Value::as_str),
            Some("call_a")
        );
        assert_eq!(
            assistant_content[1].get("id").and_then(Value::as_str),
            Some("call_b")
        );

        assert_eq!(
            messages[1].get("role").and_then(Value::as_str),
            Some("user")
        );
        let user_content = messages[1]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("user content array"))?;
        assert_eq!(user_content.len(), 2);
        assert_eq!(
            user_content[0].get("type").and_then(Value::as_str),
            Some("tool_result")
        );
        assert_eq!(
            user_content[0].get("tool_use_id").and_then(Value::as_str),
            Some("call_a")
        );
        assert_eq!(
            user_content[1].get("tool_use_id").and_then(Value::as_str),
            Some("call_b")
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_grouped_tool_result_keeps_is_error_flag() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_a"),
            "get_weather",
            serde_json::json!({"location": "Paris"}),
        );
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_b"),
            "get_weather",
            serde_json::json!({"location": "Berlin"}),
        );
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_a"),
            ToolCallResult::success(serde_json::json!({"temp": 20})),
            5,
        );
        history.push_tool_result(
            harw_types::ToolCallId::from_str("call_b"),
            ToolCallResult::error("boom"),
            5,
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;
        let user_content = messages[1]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("user content array"))?;
        assert!(user_content[0].get("is_error").is_none());
        assert_eq!(
            user_content[1].get("is_error").and_then(Value::as_bool),
            Some(true)
        );
        Ok(())
    }

    #[test]
    fn test_build_messages_body_assistant_text_message_does_not_absorb_tool_use() -> TestResult {
        let mut history = harw_core::ConversationHistory::new();
        history.push_assistant_text("here you go", None);
        history.push_tool_call(
            harw_types::ToolCallId::from_str("call_a"),
            "get_weather",
            serde_json::json!({"location": "Paris"}),
        );
        let request = ModelRequest {
            stream: None,
            system_prompt: String::new(),
            instruction_fragments: Vec::new(),
            context: Vec::new(),
            history,
            tools: Vec::new(),
            context_assembly: Default::default(),
            reasoning_effort: None,
            model_id: None,
            provider_id: None,
            data_block: None,
            max_output_tokens: None,
            tool_result_max_bytes: None,
            cancel: None,
            identity: None,
        };
        let body = build_messages_body("m", 256, &request);
        let messages = body
            .get("messages")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("messages"))?;

        // Text message keeps a string `content`; the tool_use block must land in
        // a separate, new assistant message rather than being appended to it.
        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages[0].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert!(
            messages[0]
                .get("content")
                .ok_or(TestError::Missing("content"))?
                .is_string()
        );

        assert_eq!(
            messages[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        let content = messages[1]
            .get("content")
            .and_then(Value::as_array)
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(
            content[0].get("type").and_then(Value::as_str),
            Some("tool_use")
        );
        Ok(())
    }

    #[test]
    fn test_extract_anthropic_tool_calls_parses_tool_use_blocks() -> TestResult {
        let body = serde_json::json!({
            "content": [
                { "type": "text", "text": "Let me check." },
                {
                    "type": "tool_use",
                    "id": "toolu_01",
                    "name": "get_weather",
                    "input": {"location": "Paris"}
                }
            ]
        });
        let calls = extract_anthropic_tool_calls(&body).map_err(ctx("valid tool-use input"))?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id.as_str(), "toolu_01");
        assert_eq!(calls[0].name.as_str(), "get_weather");
        assert_eq!(
            calls[0].arguments.get("location").and_then(Value::as_str),
            Some("Paris")
        );
        Ok(())
    }

    #[test]
    fn test_extract_anthropic_tool_calls_empty_when_no_tool_use() -> TestResult {
        let body = serde_json::json!({ "content": [{ "type": "text", "text": "hi" }] });
        assert!(
            extract_anthropic_tool_calls(&body)
                .map_err(ctx("no tool-use blocks"))?
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_missing_id_without_partial_calls() {
        let body = serde_json::json!({
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_valid",
                    "name": "valid_tool",
                    "input": {}
                },
                { "type": "tool_use", "name": "missing_id", "input": {} }
            ]
        });

        assert!(matches!(
            extract_anthropic_tool_calls(&body),
            Err(AnthropicToolCallParseError::MissingId)
        ));
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_missing_name_without_partial_calls() {
        let body = serde_json::json!({
            "content": [
                {
                    "type": "tool_use",
                    "id": "toolu_valid",
                    "name": "valid_tool",
                    "input": {}
                },
                { "type": "tool_use", "id": "missing_name", "input": {} }
            ]
        });

        assert!(matches!(
            extract_anthropic_tool_calls(&body),
            Err(AnthropicToolCallParseError::MissingName)
        ));
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_non_string_id_and_name() {
        for (field, expected_error) in [
            ("id", AnthropicToolCallParseError::MissingId),
            ("name", AnthropicToolCallParseError::MissingName),
        ] {
            let body = serde_json::json!({
                "content": [
                    {
                        "type": "tool_use",
                        "id": "toolu_valid",
                        "name": "valid_tool",
                        "input": {}
                    },
                    {
                        "type": "tool_use",
                        "id": "toolu_invalid",
                        "name": "invalid_tool",
                        "input": {}
                    }
                ]
            });
            let mut body = body;
            body["content"][1][field] = serde_json::json!(42);

            assert!(matches!(
                extract_anthropic_tool_calls(&body),
                Err(error) if error == expected_error
            ));
        }
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_missing_input() {
        let body = serde_json::json!({
            "content": [{"type": "tool_use", "id": "toolu_01", "name": "get_weather"}]
        });

        assert!(extract_anthropic_tool_calls(&body).is_err());
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_null_input() {
        let body = serde_json::json!({
            "content": [{
                "type": "tool_use",
                "id": "toolu_01",
                "name": "get_weather",
                "input": null
            }]
        });

        assert!(extract_anthropic_tool_calls(&body).is_err());
    }

    #[test]
    fn test_extract_anthropic_tool_calls_rejects_scalar_input() {
        let body = serde_json::json!({
            "content": [{
                "type": "tool_use",
                "id": "toolu_01",
                "name": "get_weather",
                "input": "Paris"
            }]
        });

        assert!(extract_anthropic_tool_calls(&body).is_err());
    }

    #[test]
    fn test_extract_anthropic_tool_calls_accepts_empty_object_input() -> TestResult {
        let body = serde_json::json!({
            "content": [{
                "type": "tool_use",
                "id": "toolu_01",
                "name": "get_weather",
                "input": {}
            }]
        });

        let calls =
            extract_anthropic_tool_calls(&body).map_err(ctx("empty object is valid input"))?;
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0]
                .arguments
                .as_object()
                .is_some_and(|object| object.is_empty())
        );
        Ok(())
    }

    #[test]
    fn binding_controls_pair_the_beta_header_with_adaptive_replay() {
        use crate::replay_bounds::ReplayPolicy::{Degrade, Strict};

        let endpoint = "https://api.anthropic.com/v1/messages";
        for (policy, behavior) in [(Degrade, "drop_block"), (Strict, "error")] {
            for original in [
                serde_json::json!({}),
                serde_json::json!({"thinking":{"type":"adaptive", "display":"omitted"}}),
            ] {
                let mut wire = original.clone();
                assert!(configure_thinking_binding(
                    &mut wire, endpoint, true, policy
                ));
                assert_eq!(wire["thinking"]["type"], "adaptive");
                assert_eq!(wire["thinking"]["display"], original["thinking"]["display"]);
                assert_eq!(
                    wire["thinking"]["block_binding"]["prefix_mismatch_behavior"],
                    behavior
                );
            }
        }
        let absent = serde_json::json!({});
        for (url, replayed, original) in [
            (endpoint, false, absent.clone()),
            (
                endpoint,
                true,
                serde_json::json!({"thinking":{"type":"disabled"}}),
            ),
            (
                endpoint,
                true,
                serde_json::json!({"thinking":{"type":"between_tools"}}),
            ),
            ("https://gateway.example/v1/messages", true, absent.clone()),
            (
                "https://api.anthropic.com.invalid/v1/messages",
                true,
                absent,
            ),
        ] {
            let mut wire = original.clone();
            assert!(!configure_thinking_binding(
                &mut wire, url, replayed, Degrade
            ));
            assert_eq!(wire, original, "{url}");
        }
    }

    #[test]
    fn binding_beta_joins_oauth_and_custom_betas_without_repeating() -> TestResult {
        let credential = AnthropicCredential::OAuth(SecretString::new("dummy".into()));
        let listed = "another-feature, thinking-binding-controls-2026-08-01";
        for (configured, binding_controls, expected) in [
            (
                "another-feature",
                true,
                vec![
                    ANTHROPIC_OAUTH_BETA,
                    "another-feature",
                    THINKING_BINDING_BETA,
                ],
            ),
            (listed, true, vec![ANTHROPIC_OAUTH_BETA, listed]),
            (
                "another-feature",
                false,
                vec![ANTHROPIC_OAUTH_BETA, "another-feature"],
            ),
        ] {
            let custom = vec![
                (
                    reqwest::header::HeaderName::from_static("anthropic-beta"),
                    reqwest::header::HeaderValue::from_static(configured),
                ),
                (
                    reqwest::header::HeaderName::from_static("x-extra"),
                    reqwest::header::HeaderValue::from_static("preserved"),
                ),
            ];
            let url = "https://api.anthropic.com/v1/messages";
            let builder = super::super::http_client_for_endpoint(url)
                .map_err(ctx("http_client"))?
                .post(url);
            let builder = apply_anthropic_credential(builder, &credential)
                .map_err(ctx("credential header"))?;
            let request = apply_custom_headers(builder, custom, binding_controls)
                .build()
                .map_err(ctx("request builds"))?;
            let betas: Vec<_> = request
                .headers()
                .get_all("anthropic-beta")
                .iter()
                .filter_map(|value| value.to_str().ok())
                .collect();
            assert_eq!(betas, expected);
            assert_eq!(request.headers()["x-extra"], "preserved");
        }
        Ok(())
    }

    #[test]
    fn anthropic_credential_headers_are_marked_sensitive() -> TestResult {
        let secret = "sk-ant-sensitive-header-value";
        for (credential, header_name) in [
            (
                AnthropicCredential::ApiKey(SecretString::new(secret.into())),
                "x-api-key",
            ),
            (
                AnthropicCredential::OAuth(SecretString::new(secret.into())),
                "authorization",
            ),
            (
                AnthropicCredential::Bearer(SecretString::new(secret.into())),
                "authorization",
            ),
        ] {
            let builder =
                super::super::http_client_for_endpoint("https://api.anthropic.com/v1/messages")
                    .map_err(ctx("http_client"))?
                    .post("https://api.anthropic.com/v1/messages");
            let request = apply_anthropic_credential(builder, &credential)
                .map_err(ctx("credential header"))?
                .build()
                .map_err(ctx("request builds"))?;
            let value = request
                .headers()
                .get(header_name)
                .ok_or(TestError::Missing(header_name))?;
            assert!(value.is_sensitive(), "{header_name}");
            assert!(!format!("{:?}", request.headers()).contains(secret));
        }
        Ok(())
    }

    #[test]
    fn official_anthropic_host_matches_default_base_url() -> TestResult {
        assert_eq!(
            reqwest::Url::parse(DEFAULT_ANTHROPIC_BASE_URL)
                .map_err(ctx("default base URL"))?
                .host_str(),
            Some(ANTHROPIC_API_HOST)
        );
        Ok(())
    }

    // ── Nebenläufigkeit & Rate-Limit-Sichtbarkeit (W6b-Parität für Anthropic) ──

    #[test]
    fn set_max_concurrency_applies_immediately_to_available_permits() -> TestResult {
        let mut provider = test_provider()?;
        provider.configure_concurrency(None);

        assert!(
            crate::ProviderLoadControl::set_max_concurrency(&provider, Some(2)),
            "provider built with configure_concurrency always has a limiter"
        );
        let status = crate::ProviderLoadControl::provider_status(&provider);
        assert_eq!(status.max_concurrency, Some(2));
        assert_eq!(status.available_permits, 2);
        Ok(())
    }

    #[test]
    fn provider_load_control_reports_false_without_configured_limiter() -> TestResult {
        let provider = test_provider()?;
        assert!(!crate::ProviderLoadControl::set_max_concurrency(
            &provider,
            Some(2)
        ));
        Ok(())
    }

    #[test]
    fn pacing_wait_reports_rate_limit_cooldown() -> TestResult {
        let provider = test_provider()?;
        assert_eq!(ModelProvider::pacing_wait(&provider), None);
        provider
            .rate_limiter_handle()
            .note_rate_limit_cooldown(Duration::from_secs(30));
        let wait = ModelProvider::pacing_wait(&provider)
            .ok_or(TestError::Missing("pacing_wait after cooldown"))?;
        assert!(
            wait <= Duration::from_secs(30),
            "wait {wait:?} exceeds 30 s"
        );
        assert!(!wait.is_zero());
        Ok(())
    }

    /// Startet einen Mock-HTTP-Server, der pro Verbindung einen eigenen
    /// Thread spawnt, die aktuell gleichzeitig offenen Verbindungen zählt,
    /// den beobachteten Höchststand (`peak`) trackt, künstlich verzögert und
    /// dann eine minimale, gültige Anthropic-Messages-Antwort zurückgibt.
    /// Gleiches Muster wie `lib.rs::tests::mock_concurrency_probe_server`,
    /// hier lokal dupliziert, weil dieses Modul keinen Zugriff auf das
    /// private Test-Fixture von `lib.rs` hat.
    fn mock_anthropic_concurrency_probe_server(
        request_count: usize,
    ) -> TestResult<(
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<TestResult>,
    )> {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind mock server"))?;
        let base_url = format!(
            "http://{}/v1/messages",
            listener.local_addr().map_err(ctx("mock address"))?
        );
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let peak_for_thread = Arc::clone(&peak);
        let handle = thread::spawn(move || -> TestResult {
            let mut connection_handles = Vec::with_capacity(request_count);
            for _ in 0..request_count {
                let (mut stream, _) = listener.accept().map_err(ctx("accept mock request"))?;
                let in_flight = Arc::clone(&in_flight);
                let peak = Arc::clone(&peak_for_thread);
                connection_handles.push(thread::spawn(move || -> TestResult {
                    let mut request_buffer = [0_u8; 4096];
                    let _read = stream
                        .read(&mut request_buffer)
                        .map_err(ctx("read mock request"))?;
                    let current = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(current, Ordering::SeqCst);
                    // Künstliche Latenz, damit gleichzeitig eingehende
                    // Requests sich zeitlich überlappen können, sofern der
                    // Client sie überhaupt gleichzeitig absetzt.
                    thread::sleep(Duration::from_millis(80));
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    let body = br#"{"content":[{"type":"text","text":"mock"}]}"#;
                    let headers = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        body.len()
                    );
                    stream
                        .write_all(headers.as_bytes())
                        .map_err(ctx("write mock response headers"))?;
                    stream
                        .write_all(body)
                        .map_err(ctx("write mock response body"))?;
                    Ok(())
                }));
            }
            for handle in connection_handles {
                handle.join().map_err(|_| {
                    TestError::Unexpected("mock connection handler panicked".to_owned())
                })??;
            }
            Ok(())
        });
        Ok((base_url, peak, handle))
    }

    #[tokio::test]
    async fn respond_honors_max_concurrency_hard_cap() -> TestResult {
        const MAX_CONCURRENCY: usize = 2;
        const REQUEST_COUNT: usize = 5;

        let (base_url, peak, server) = mock_anthropic_concurrency_probe_server(REQUEST_COUNT)?;

        let mut provider = AnthropicMessagesProvider::new(
            base_url,
            "configured-model",
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))?;
        provider.configure_concurrency(Some(MAX_CONCURRENCY));
        let provider = Arc::new(provider);

        let mut handles = Vec::with_capacity(REQUEST_COUNT);
        for _ in 0..REQUEST_COUNT {
            let provider = Arc::clone(&provider);
            handles.push(tokio::spawn(async move {
                provider
                    .respond(request_with_ids(None, None))
                    .await
                    .map(|_| ())
                    .map_err(ctx("mock anthropic response parses"))
            }));
        }
        for handle in handles {
            handle.await.map_err(ctx("respond task completes"))??;
        }
        server
            .join()
            .map_err(|_| TestError::Unexpected("mock server thread panicked".to_owned()))??;

        assert!(
            peak.load(std::sync::atomic::Ordering::SeqCst) <= MAX_CONCURRENCY,
            "observed more than {MAX_CONCURRENCY} requests in flight simultaneously"
        );
        Ok(())
    }

    #[tokio::test]
    async fn respond_preserves_partial_anthropic_stream_without_fabricating_a_limit() -> TestResult
    {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        for (explicit_limit, transport_error, expected) in [
            (false, false, StopReason::StreamInterrupted),
            (false, true, StopReason::StreamTransportInterrupted),
            (true, false, StopReason::MaxTokens),
            (true, true, StopReason::MaxTokens),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind SSE fixture"))?;
            let url = format!(
                "http://{}/v1/messages",
                listener.local_addr().map_err(ctx("SSE fixture address"))?
            );
            let server = thread::spawn(move || -> TestResult<()> {
                let (mut stream, _) = listener.accept().map_err(ctx("accept SSE request"))?;
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer).map_err(ctx("read SSE request"))?;
                let start = serde_json::json!({
                    "type":"message_start", "message":{"stop_reason":null,"usage":{"input_tokens":7}}
                });
                let text = serde_json::json!({
                    "type":"content_block_start", "index":0, "content_block":{"type":"text","text":""}
                });
                let delta = serde_json::json!({
                    "type":"content_block_delta", "index":0, "delta":{"type":"text_delta","text":"visible prefix"}
                });
                let mut body = format!("data: {start}\n\ndata: {text}\n\ndata: {delta}\n\n");
                if explicit_limit {
                    let stop_block = serde_json::json!({"type":"content_block_stop","index":0});
                    let stop = serde_json::json!({
                        "type":"message_delta","delta":{"stop_reason":"max_tokens"},
                        "usage":{"output_tokens":8}
                    });
                    body.push_str(&format!("data: {stop_block}\n\ndata: {stop}\n\n"));
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len() + if transport_error { 1 } else { 0 },
                )
                .map_err(ctx("write SSE response"))?;
                Ok(())
            });
            let provider = AnthropicMessagesProvider::new(
                url,
                "configured-model",
                AnthropicCredential::ApiKey(SecretString::new("fixture".into())),
            )
            .map_err(ctx("construct SSE fixture provider"))?;
            let mut request = request_with_ids(None, None);
            request.stream = Some(harw_core::StreamSink::new(|_| {}));
            let response = provider
                .respond(request)
                .await
                .map_err(ctx("classify Anthropic SSE finish"))?;
            server
                .join()
                .map_err(|_| TestError::Unexpected("mock server thread panicked".to_owned()))??;
            assert_eq!(response.stop, expected);
            assert_eq!(response.message.as_deref(), Some("visible prefix"));
            assert_eq!(response.usage.input_tokens, 7);
            assert_eq!(
                response.usage.output_tokens,
                if explicit_limit { 8 } else { 0 }
            );
            assert!(response.tool_calls.is_empty());
            assert!(response.reasoning.is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn respond_records_rate_limited_count_on_429() -> TestResult {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind mock server"))?;
        let base_url = format!(
            "http://{}/v1/messages",
            listener.local_addr().map_err(ctx("mock address"))?
        );
        let server = thread::spawn(move || -> TestResult {
            let (mut stream, _) = listener.accept().map_err(ctx("accept mock request"))?;
            let mut request_buffer = [0_u8; 4096];
            let _read = stream
                .read(&mut request_buffer)
                .map_err(ctx("read mock request"))?;
            let body =
                br#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#;
            let headers = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\nretry-after: 1\r\n\r\n",
                body.len()
            );
            stream
                .write_all(headers.as_bytes())
                .map_err(ctx("write mock response headers"))?;
            stream
                .write_all(body)
                .map_err(ctx("write mock response body"))?;
            Ok(())
        });

        let provider = AnthropicMessagesProvider::new(
            base_url,
            "configured-model",
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))?;

        assert_eq!(provider.rate_limiter_handle().rate_limited_count(), 0);
        let response = provider.respond(request_with_ids(None, None)).await;
        let Err(error) = response else {
            return Err(TestError::Unexpected(
                "429 must surface as an error".to_owned(),
            ));
        };
        assert!(matches!(error, ModelError::RateLimited { .. }));
        assert_eq!(provider.rate_limiter_handle().rate_limited_count(), 1);

        server
            .join()
            .map_err(|_| TestError::Unexpected("mock server thread panicked".to_owned()))??;

        Ok(())
    }

    #[tokio::test]
    async fn respond_quota_exceeded_429_still_sets_pacing_cooldown() -> TestResult {
        // Regression: eine 429-Antwort mit Kontingent-Fehlercode (klassifiziert
        // als `ModelError::QuotaExceeded`, nicht `RateLimited`) muss dieselbe
        // gemeinsame Abkühlphase setzen wie ein „normales" 429 — siehe
        // `respond_once`, das den Aufruf jetzt vor der Klassifikation
        // ausführt (mirrort `lib.rs::respond`).
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind mock server"))?;
        let base_url = format!(
            "http://{}/v1/messages",
            listener.local_addr().map_err(ctx("mock address"))?
        );
        let server = thread::spawn(move || -> TestResult {
            let (mut stream, _) = listener.accept().map_err(ctx("accept mock request"))?;
            let mut request_buffer = [0_u8; 4096];
            let _read = stream
                .read(&mut request_buffer)
                .map_err(ctx("read mock request"))?;
            let body = br#"{"type":"error","error":{"type":"insufficient_quota","message":"quota exceeded"}}"#;
            let headers = format!(
                "HTTP/1.1 429 Too Many Requests\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\nretry-after: 5\r\n\r\n",
                body.len()
            );
            stream
                .write_all(headers.as_bytes())
                .map_err(ctx("write mock response headers"))?;
            stream
                .write_all(body)
                .map_err(ctx("write mock response body"))?;
            Ok(())
        });

        let provider = AnthropicMessagesProvider::new(
            base_url,
            "configured-model",
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))?;

        assert_eq!(ModelProvider::pacing_wait(&provider), None);
        let response = provider.respond(request_with_ids(None, None)).await;
        let Err(error) = response else {
            return Err(TestError::Unexpected(
                "quota-exceeded 429 must surface as an error".to_owned(),
            ));
        };
        assert!(
            matches!(error, ModelError::QuotaExceeded { .. }),
            "expected QuotaExceeded, got {error:?}"
        );
        let wait = ModelProvider::pacing_wait(&provider)
            .ok_or(TestError::Missing("pacing_wait after quota-exceeded 429"))?;
        assert!(!wait.is_zero());
        assert!(
            wait <= Duration::from_secs(5),
            "wait {wait:?} exceeds the 5 s retry-after hint"
        );

        server
            .join()
            .map_err(|_| TestError::Unexpected("mock server thread panicked".to_owned()))??;

        Ok(())
    }

    #[test]
    fn test_anthropic_error_for_status_529_overloaded_is_transient() {
        let body = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let error = anthropic_error_for_status(529, Some("req-1"), None, None, body);
        assert!(matches!(
            error,
            ModelError::Transient {
                status: Some(529),
                retry_after_secs: None,
                ..
            }
        ));
        assert!(error.is_retryable());
    }

    #[test]
    fn test_anthropic_error_for_status_503_is_transient_with_retry_after() {
        let error = anthropic_error_for_status(503, None, Some("4"), None, "upstream down");
        assert!(matches!(
            error,
            ModelError::Transient {
                status: Some(503),
                retry_after_secs: Some(4),
                ..
            }
        ));
        assert!(error.is_retryable());
        assert!(!error.to_string().contains("upstream down"));
    }

    #[test]
    fn test_anthropic_error_for_status_429_uses_retry_after_ms() {
        let body =
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"rate limited"}}"#;
        let error = anthropic_error_for_status(429, None, Some("30"), Some("1500"), body);
        assert!(matches!(
            error,
            ModelError::RateLimited {
                retry_after_secs: 2,
                ..
            }
        ));
        assert!(error.is_retryable());
    }

    #[test]
    fn test_anthropic_error_for_status_429_without_hint_falls_back_to_default() {
        let error = anthropic_error_for_status(429, None, None, None, "{}");
        assert!(matches!(
            error,
            ModelError::RateLimited {
                retry_after_secs: 30,
                ..
            }
        ));
    }

    fn header_map(pairs: &[(&'static str, &str)]) -> TestResult<reqwest::header::HeaderMap> {
        let mut headers = reqwest::header::HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                *name,
                reqwest::header::HeaderValue::from_str(value).map_err(ctx("header value"))?,
            );
        }
        Ok(headers)
    }

    /// Export 429: die Meldung nennt das erschöpfte Limit; ohne
    /// `retry-after` wird dessen Reset zum Wartehinweis.
    #[test]
    fn test_rate_limit_diagnosis_names_exhausted_limits_and_reset() -> TestResult {
        // 2026-09-24T19:40:00Z = 1790278800
        let now = 1_790_278_800.0;
        let headers = header_map(&[
            ("anthropic-ratelimit-requests-limit", "50"),
            ("anthropic-ratelimit-requests-remaining", "49"),
            ("anthropic-ratelimit-input-tokens-limit", "30000"),
            ("anthropic-ratelimit-input-tokens-remaining", "0"),
            (
                "anthropic-ratelimit-input-tokens-reset",
                "2026-09-24T19:40:42Z",
            ),
        ])?;
        let diagnosis = anthropic_rate_limit_diagnosis(&headers, now);
        assert_eq!(diagnosis.reset_secs, Some(42));
        assert_eq!(
            diagnosis.summary.as_deref(),
            Some("Limit: input-tokens 0/30000, Reset in 42 s")
        );

        let error = anthropic_error_for_status(
            429,
            None,
            None,
            None,
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#,
        );
        let error = apply_rate_limit_diagnosis(error, &diagnosis, false);
        let ModelError::RateLimited {
            retry_after_secs,
            message,
        } = &error
        else {
            return Err(TestError::Unexpected(format!("{error:?}")));
        };
        assert_eq!(*retry_after_secs, 42);
        assert!(message.contains("rate_limit_error: Error"), "{message}");
        assert!(
            message.contains("[Limit: input-tokens 0/30000"),
            "{message}"
        );

        // Ein expliziter `retry-after` bleibt maßgeblich.
        let hinted = apply_rate_limit_diagnosis(
            ModelError::RateLimited {
                retry_after_secs: 7,
                message: "m".to_owned(),
            },
            &diagnosis,
            true,
        );
        assert!(matches!(
            hinted,
            ModelError::RateLimited {
                retry_after_secs: 7,
                ..
            }
        ));
        Ok(())
    }

    /// Abo-/OAuth-Limits (`anthropic-ratelimit-unified-*`).
    #[test]
    fn test_rate_limit_diagnosis_reports_unified_subscription_limit() -> TestResult {
        let now = 1_000.0;
        let headers = header_map(&[
            ("anthropic-ratelimit-unified-status", "rejected"),
            (
                "anthropic-ratelimit-unified-representative-claim",
                "five_hour",
            ),
            ("anthropic-ratelimit-unified-reset", "4600"),
        ])?;
        let diagnosis = anthropic_rate_limit_diagnosis(&headers, now);
        assert_eq!(diagnosis.reset_secs, Some(3_600));
        assert_eq!(
            diagnosis.summary.as_deref(),
            Some("Limit: Abo-Limit rejected (five_hour), Reset in 3600 s")
        );
        let allowed = header_map(&[("anthropic-ratelimit-unified-status", "allowed")])?;
        assert_eq!(
            anthropic_rate_limit_diagnosis(&allowed, now),
            RateLimitDiagnosis::default()
        );
        Ok(())
    }

    #[test]
    fn test_anthropic_error_for_status_auth_and_invalid_are_not_retryable() {
        let auth = anthropic_error_for_status(401, None, None, None, "{}");
        assert!(matches!(auth, ModelError::Auth { .. }));
        assert!(!auth.is_retryable());
        let forbidden = anthropic_error_for_status(403, None, None, None, "{}");
        assert!(matches!(forbidden, ModelError::Auth { .. }));
        let invalid = anthropic_error_for_status(
            400,
            None,
            None,
            None,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#,
        );
        assert!(matches!(invalid, ModelError::RequestFailed(_)));
        assert!(!invalid.is_retryable());
    }

    #[tokio::test]
    async fn respond_maps_request_timeout_to_retryable_timeout() -> TestResult {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").map_err(ctx("bind mock server"))?;
        let base_url = format!(
            "http://{}/v1/messages",
            listener.local_addr().map_err(ctx("mock address"))?
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let server = thread::spawn(move || -> TestResult {
            // Verbindung annehmen, aber nie antworten, bis der Test fertig ist.
            let (_stream, _) = listener.accept().map_err(ctx("accept mock request"))?;
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            Ok(())
        });

        let mut provider = AnthropicMessagesProvider::new(
            base_url,
            "configured-model",
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))?;
        provider.request_timeout = Duration::from_millis(100);

        let response = provider.respond(request_with_ids(None, None)).await;
        let _ = release_tx.send(());
        server
            .join()
            .map_err(|_| TestError::Unexpected("mock server thread panicked".to_owned()))??;

        let Err(error) = response else {
            return Err(TestError::Unexpected(
                "stalled server must surface as an error".to_owned(),
            ));
        };
        assert!(
            matches!(error, ModelError::Timeout { .. }),
            "expected Timeout, got {error:?}"
        );
        assert!(error.is_retryable());
        Ok(())
    }

    const DEFER_MODEL: &str = "claude-opus-5-5";
    const OFFICIAL_URL: &str = "https://api.anthropic.com/v1/messages";

    fn named_tool(name: &str) -> ToolSpec {
        ToolSpec::Function(harw_tools::FunctionToolSpec {
            name: ToolName::new(name),
            description: format!("Help for {name}"),
            parameters: harw_tools::JsonSchema {
                schema_type: Some(harw_tools::JsonSchemaType::Object),
                ..Default::default()
            },
            strict: false,
        })
    }

    /// Request mit den residenten Tools plus `revealed`, sortiert wie der
    /// Katalog in harw-core.
    fn discovery_request(
        history: &harw_core::ConversationHistory,
        revealed: &[&str],
    ) -> ModelRequest {
        let mut names = RESIDENT_TOOL_NAMES.to_vec();
        names.extend_from_slice(revealed);
        names.sort_unstable();
        let mut request = request_with_history(history.clone());
        request.system_prompt = "SYS".to_owned();
        request.tools = names.into_iter().map(named_tool).collect();
        request
    }

    fn described(names: &[&str]) -> Vec<Value> {
        names
            .iter()
            .map(|name| {
                serde_json::json!({
                    "type": "function",
                    "name": name,
                    "description": format!("Help for {name}"),
                    "parameters": {"type": "object"},
                })
            })
            .collect()
    }

    fn page(tools: &[&str], next_cursor: Option<&str>, loaded: &[&str]) -> Value {
        serde_json::json!({
            "tools": tools,
            "next_cursor": next_cursor,
            "described_tools": described(loaded),
        })
    }

    fn user_history() -> harw_core::ConversationHistory {
        let mut history = harw_core::ConversationHistory::new();
        history.push_user_text("read the file");
        history
    }

    fn push_call(history: &mut harw_core::ConversationHistory, id: &str, tool: &str) {
        history.push_tool_call(
            ToolCallId::from_str(id.to_owned()),
            tool,
            serde_json::json!({}),
        );
    }

    fn push_text_result(history: &mut harw_core::ConversationHistory, id: &str, text: String) {
        history.push_tool_result(
            ToolCallId::from_str(id.to_owned()),
            ToolCallResult::success(Value::String(text)),
            1,
        );
    }

    /// Ein abgeschlossener Discovery-Aufruf mit JSON-Text als Ergebnis.
    fn push_discovery(
        history: &mut harw_core::ConversationHistory,
        id: &str,
        tool: &str,
        result: &Value,
    ) {
        push_call(history, id, tool);
        push_text_result(history, id, result.to_string());
    }

    fn deferring_body(request: &ModelRequest) -> Value {
        let mut request = request.clone();
        let discovery = load_discovered_tools(&mut request);
        build_messages_body_for(DEFER_MODEL, 256, &request, &discovery)
    }

    /// Die nachgeladenen Definitionen als JSON, in Reihenfolge.
    fn deferred_tool_json(body: &Value) -> TestResult<Vec<String>> {
        body_tools(body)?
            .iter()
            .filter(|tool| crate::cache_strategy::is_deferred_tool(tool))
            .map(|tool| serde_json::to_string(tool).map_err(ctx("serialize deferred tool")))
            .collect()
    }

    fn push_user_turn(history: &mut harw_core::ConversationHistory) {
        history.push_assistant_text("done", None);
        history.push_user_text("and now the next task");
    }

    fn public_body(request: &ModelRequest) -> Value {
        build_messages_body(DEFER_MODEL, 256, request)
    }

    fn body_tools(body: &Value) -> TestResult<&[Value]> {
        body.get("tools")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or(TestError::Missing("tools"))
    }

    /// Wire-Namen der nachgeladenen Tools; prüft, dass sie am Ende stehen.
    fn deferred_names(body: &Value) -> TestResult<Vec<&str>> {
        let tools = body_tools(body)?;
        let first = tools
            .iter()
            .position(crate::cache_strategy::is_deferred_tool)
            .unwrap_or(tools.len());
        assert!(
            tools[..first]
                .iter()
                .all(|tool| tool.get("defer_loading").is_none())
        );
        assert!(
            tools[first..]
                .iter()
                .all(crate::cache_strategy::is_deferred_tool)
        );
        Ok(tools[first..]
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect())
    }

    /// Alle `tool_reference`-Namen in Reihenfolge; prüft, dass ein
    /// `content`-Array nichts anderes enthält.
    fn reference_names(body: &Value) -> TestResult<Vec<&str>> {
        let mut names = Vec::new();
        for block in body_messages(body)?
            .iter()
            .filter_map(|message| message["content"].as_array())
            .flatten()
            .filter_map(|block| block["content"].as_array())
            .flatten()
        {
            assert_eq!(block["type"], "tool_reference");
            names.push(
                block["tool_name"]
                    .as_str()
                    .ok_or(TestError::Missing("tool_name"))?,
            );
        }
        Ok(names)
    }

    fn resident_tool_bytes(body: &Value) -> TestResult<Vec<u8>> {
        let resident: Vec<&Value> = body_tools(body)?
            .iter()
            .filter(|tool| !crate::cache_strategy::is_deferred_tool(tool))
            .collect();
        serde_json::to_vec(&resident).map_err(ctx("serialize resident tools"))
    }

    fn assert_prefix_kept(earlier: &Value, later: &Value) -> TestResult {
        assert_eq!(resident_tool_bytes(earlier)?, resident_tool_bytes(later)?);
        assert_eq!(earlier["system"], later["system"]);
        let old = body_messages(earlier)?;
        let new = body_messages(later)?;
        assert!(old.len() < new.len());
        for (old, new) in old.iter().zip(new) {
            assert_eq!(
                serde_json::to_vec(old).map_err(ctx("serialize earlier message"))?,
                serde_json::to_vec(new).map_err(ctx("serialize later message"))?
            );
        }
        Ok(())
    }

    #[test]
    fn discovery_keeps_the_cached_prefix_byte_identical() -> TestResult {
        let mut history = user_history();
        let start = deferring_body(&discovery_request(&history, &[]));
        assert!(deferred_names(&start)?.is_empty());

        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read", "fs.write"], Some("more"), &["fs.read"]),
        );
        let first = deferring_body(&discovery_request(&history, &["fs.read"]));
        assert_prefix_kept(&start, &first)?;
        assert_eq!(deferred_names(&first)?, ["fs_read"]);
        assert_eq!(reference_names(&first)?, ["fs_read"]);

        push_discovery(
            &mut history,
            "c2",
            TOOL_DISCOVER_NAME,
            &serde_json::json!({
                "results": [{"query": "shell", "tools": ["shell.exec"], "next_cursor": null}],
                "described_tools": described(&["shell.exec"]),
            }),
        );
        let second = deferring_body(&discovery_request(&history, &["fs.read", "shell.exec"]));
        assert_prefix_kept(&start, &second)?;
        assert_prefix_kept(&first, &second)?;
        assert_eq!(deferred_names(&second)?, ["fs_read", "shell_exec"]);
        assert_eq!(reference_names(&second)?, ["fs_read", "shell_exec"]);
        Ok(())
    }

    #[test]
    fn cache_marker_sits_on_the_last_resident_tool() -> TestResult {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let mut body = deferring_body(&discovery_request(&history, &["fs.read"]));
        crate::cache_strategy::apply_messages_cache_control(
            &mut body,
            crate::cache_strategy::CacheStrategy::ExplicitEphemeral { max_breakpoints: 4 },
        );
        assert_eq!(deferred_names(&body)?, ["fs_read"]);
        let marked: Vec<&str> = body_tools(&body)?
            .iter()
            .filter(|tool| tool.get("cache_control").is_some())
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(marked, ["tool_discover"]);
        Ok(())
    }

    #[test]
    fn discovery_references_offered_and_past_definitions() -> TestResult {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read", "fs.write"], None, &["fs.read", "fs.write"]),
        );
        let body = deferring_body(&discovery_request(&history, &["fs.read"]));
        assert_eq!(reference_names(&body)?, ["fs_read", "fs_write"]);
        assert_eq!(deferred_names(&body)?, ["fs_read", "fs_write"]);
        let content = body_messages(&body)?[2]["content"]
            .as_array()
            .ok_or(TestError::Missing("content array"))?;
        assert_eq!(content.len(), 1);
        Ok(())
    }

    #[test]
    fn evicted_tool_keeps_its_reference_and_definition() -> TestResult {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let offered = deferring_body(&discovery_request(&history, &["fs.read"]));
        let evicted = deferring_body(&discovery_request(&history, &[]));
        assert_eq!(reference_names(&evicted)?, ["fs_read"]);
        assert_eq!(offered, evicted);
        Ok(())
    }

    #[test]
    fn a_new_user_turn_keeps_the_prefix_of_an_earlier_discovery() -> TestResult {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read", "fs.write"], Some("more"), &["fs.read"]),
        );
        let first = deferring_body(&discovery_request(&history, &["fs.read"]));
        push_user_turn(&mut history);
        let second = deferring_body(&discovery_request(&history, &[]));
        assert_prefix_kept(&first, &second)?;
        assert_eq!(reference_names(&second)?, ["fs_read"]);
        assert_eq!(deferred_tool_json(&first)?.len(), 1);
        assert_eq!(deferred_tool_json(&first)?, deferred_tool_json(&second)?);
        Ok(())
    }

    #[test]
    fn a_seventh_reveal_keeps_the_prefix_of_the_first_six() -> TestResult {
        let names = ["t.a", "t.b", "t.c", "t.d", "t.e", "t.f", "t.g"];
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&names[..6], None, &names[..6]),
        );
        let six = deferring_body(&discovery_request(&history, &names[..6]));
        push_discovery(
            &mut history,
            "c2",
            TOOL_DISCOVER_NAME,
            &page(&names[6..], None, &names[6..]),
        );
        let seven = deferring_body(&discovery_request(&history, &names[1..]));
        assert_prefix_kept(&six, &seven)?;
        let wire = ["t_a", "t_b", "t_c", "t_d", "t_e", "t_f", "t_g"];
        assert_eq!(reference_names(&seven)?, wire);
        assert_eq!(deferred_names(&seven)?, wire);
        assert_eq!(
            deferred_tool_json(&six)?,
            deferred_tool_json(&seven)?[..6].to_vec()
        );
        Ok(())
    }

    #[test]
    fn offered_and_past_definitions_have_the_same_bytes() -> TestResult {
        let property = |default: Option<Value>, enum_values: Option<Vec<Value>>| JsonSchema {
            default,
            enum_values,
            ..Default::default()
        };
        let nested = JsonSchema {
            schema_type: Some(JsonSchemaType::Object),
            properties: Some(BTreeMap::from([(
                "ratio".to_owned(),
                property(Some(serde_json::json!(0.1)), None),
            )])),
            ..Default::default()
        };
        let spec = ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new("fs.read"),
            description: "Help for fs.read".to_owned(),
            parameters: JsonSchema {
                schema_type: Some(JsonSchemaType::Object),
                properties: Some(BTreeMap::from([
                    ("empty".to_owned(), property(Some(Value::Null), None)),
                    (
                        "mode".to_owned(),
                        property(
                            None,
                            Some(vec![serde_json::json!({"z": 1, "a": 2.5}), Value::Null]),
                        ),
                    ),
                    ("nested".to_owned(), nested),
                ])),
                ..Default::default()
            },
            strict: true,
        });
        let mut history = user_history();
        push_call(&mut history, "c1", TOOL_DESCRIBE_NAME);
        push_text_result(
            &mut history,
            "c1",
            serde_json::to_string(&spec).map_err(ctx("serialize definition"))?,
        );
        let mut request = discovery_request(&history, &[]);
        let past = deferring_body(&request);
        request.tools.push(spec);
        let offered = deferring_body(&request);
        assert_eq!(deferred_names(&past)?, ["fs_read"]);
        assert_eq!(deferred_tool_json(&past)?, deferred_tool_json(&offered)?);
        assert_eq!(past, offered);
        Ok(())
    }

    #[test]
    fn a_tool_known_only_from_history_is_decoded_to_its_own_name() -> TestResult {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let mut request = discovery_request(&history, &[]);
        load_discovered_tools(&mut request);
        let raw = serde_json::json!({"stop_reason": "tool_use", "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "fs_read", "input": {}},
        ]});
        let response = test_provider()?
            .interpret_body(&request, DEFER_MODEL, &raw)
            .map_err(ctx("interpret reply"))?;
        let names: Vec<&str> = response
            .tool_calls
            .iter()
            .map(|call| call.name.as_str())
            .collect();
        assert_eq!(names, ["fs.read"]);
        Ok(())
    }

    #[test]
    fn unsafe_past_definitions_are_never_sent() {
        let definition = |name: &str, description: String, parameters: Value| {
            serde_json::json!({
                "type": "function", "name": name,
                "description": description, "parameters": parameters,
            })
        };
        let plain = |name: &str| {
            definition(
                name,
                "short".to_owned(),
                serde_json::json!({"type": "object"}),
            )
        };
        for (label, definitions) in [
            (
                "malformed parameters",
                vec![definition(
                    "fs.read",
                    "short".to_owned(),
                    serde_json::json!({"type": "object", "properties": 7}),
                )],
            ),
            (
                "no object type",
                vec![definition(
                    "fs.read",
                    "short".to_owned(),
                    serde_json::json!({}),
                )],
            ),
            (
                "oversized",
                vec![definition(
                    "fs.read",
                    "x".repeat(MAX_LOADED_DEFINITION_BYTES),
                    serde_json::json!({"type": "object"}),
                )],
            ),
            ("whitespace", vec![plain("fs read")]),
            ("handoff", vec![plain("transfer_to_reviewer")]),
            ("resident", vec![plain("ask_user")]),
            ("collision", vec![plain("a.b"), plain("a_b")]),
            ("collision with a resident", vec![plain("tool_discover")]),
        ] {
            let mut history = user_history();
            push_discovery(
                &mut history,
                "c1",
                TOOL_DISCOVER_NAME,
                &serde_json::json!({
                    "tools": [], "next_cursor": null, "described_tools": definitions,
                }),
            );
            let request = discovery_request(&history, &[]);
            assert_eq!(deferring_body(&request), public_body(&request), "{label}");
        }
    }

    #[test]
    fn past_definitions_are_bounded_in_number_and_size() -> TestResult {
        let sized = |index: usize, bytes: usize| {
            serde_json::json!({
                "type": "function", "name": format!("t.n{index}"),
                "description": "x".repeat(bytes), "parameters": {"type": "object"},
            })
        };
        for (bytes, limit) in [(1, MAX_LOADED_DEFINITIONS), (60 * 1024, 4)] {
            let mut history = user_history();
            for index in 0..limit {
                let id = format!("c{index}");
                push_discovery(&mut history, &id, TOOL_DESCRIBE_NAME, &sized(index, bytes));
            }
            let full = deferring_body(&discovery_request(&history, &[]));
            assert_eq!(deferred_names(&full)?.len(), limit);

            push_discovery(
                &mut history,
                "later",
                TOOL_DESCRIBE_NAME,
                &sized(limit, bytes),
            );
            let later = deferring_body(&discovery_request(&history, &[]));
            assert_prefix_kept(&full, &later)?;
            assert_eq!(deferred_tool_json(&full)?, deferred_tool_json(&later)?);

            // An offered tool stays usable, and moves none of the others.
            let name = format!("t.n{limit}");
            let offered = deferring_body(&discovery_request(&history, &[name.as_str()]));
            assert_prefix_kept(&full, &offered)?;
            assert_eq!(deferred_names(&offered)?.len(), limit + 1);
            assert_eq!(
                deferred_tool_json(&full)?,
                deferred_tool_json(&offered)?[..limit].to_vec()
            );
        }
        Ok(())
    }

    #[test]
    fn a_shortened_result_still_references_its_offered_tool() -> TestResult {
        let mut history = user_history();
        let start = deferring_body(&discovery_request(&history, &[]));
        history.push_tool_call(
            ToolCallId::from_str("c1".to_owned()),
            TOOL_DISCOVER_NAME,
            serde_json::json!({"query": "fs"}),
        );
        push_text_result(
            &mut history,
            "c1",
            "{\"described_tools\":[{\"description\":\"He[Tool-Ergebnis gekürzt: 9 Bytes \
             ausgelassen]],\"next_cursor\":null,\"tools\":[\"fs.read\"]}"
                .to_owned(),
        );
        let discovered = deferring_body(&discovery_request(&history, &["fs.read"]));
        assert_prefix_kept(&start, &discovered)?;
        assert_eq!(deferred_names(&discovered)?, ["fs_read"]);
        assert_eq!(reference_names(&discovered)?, ["fs_read"]);
        let shortened = &body_messages(&discovered)?[2]["content"][1]["text"];
        assert!(
            shortened
                .as_str()
                .is_some_and(|text| text.contains("gekürzt"))
        );

        history.push_tool_call(
            ToolCallId::from_str("c2".to_owned()),
            TOOL_DESCRIBE_NAME,
            serde_json::json!({"name": "shell.exec"}),
        );
        push_text_result(
            &mut history,
            "c2",
            "{\"description\":\"He[Tool-Ergebnis gekürzt: 9 Bytes ausgelassen]\"}}".to_owned(),
        );
        let described = deferring_body(&discovery_request(&history, &["fs.read", "shell.exec"]));
        assert_prefix_kept(&discovered, &described)?;
        assert_eq!(deferred_names(&described)?, ["fs_read", "shell_exec"]);
        assert_eq!(reference_names(&described)?, ["fs_read", "shell_exec"]);

        // Without an offer there is no definition left to refer to.
        push_user_turn(&mut history);
        let expired = discovery_request(&history, &[]);
        assert_eq!(deferring_body(&expired), public_body(&expired));
        Ok(())
    }

    fn push_shortened(history: &mut harw_core::ConversationHistory, id: &str, name: &str) {
        push_call(history, id, TOOL_DISCOVER_NAME);
        push_text_result(
            history,
            id,
            format!(
                "{{\"tools\":[\"{name}\"],\"x\":\"He[Tool-Ergebnis gekürzt: 9 Bytes ausgelassen]"
            ),
        );
    }

    #[test]
    fn every_deferred_tool_has_a_reference() -> TestResult {
        let mut twice = user_history();
        push_shortened(&mut twice, "c1", "fs.read");
        let once = deferring_body(&discovery_request(&twice, &["fs.read"]));
        push_shortened(&mut twice, "c2", "fs.read");
        let again = deferring_body(&discovery_request(&twice, &["fs.read"]));
        assert_prefix_kept(&once, &again)?;
        assert_eq!(reference_names(&again)?, ["fs_read", "fs_read"]);

        // Found again after a new message: the older result stays as it is.
        push_user_turn(&mut twice);
        let expired = deferring_body(&discovery_request(&twice, &[]));
        push_shortened(&mut twice, "c3", "fs.read");
        let found = deferring_body(&discovery_request(&twice, &["fs.read"]));
        assert_prefix_kept(&expired, &found)?;
        assert_eq!(reference_names(&found)?, ["fs_read"]);

        // Still offered although only an older result names it.
        push_user_turn(&mut twice);
        let kept = deferring_body(&discovery_request(&twice, &["fs.read"]));
        assert_eq!(deferred_names(&kept)?, ["fs_read"]);
        assert_eq!(reference_names(&kept)?, ["fs_read"]);

        let large = ToolSpec::Function(FunctionToolSpec {
            name: ToolName::new("fs.large"),
            description: "x".repeat(MAX_LOADED_DEFINITION_BYTES),
            parameters: JsonSchema {
                schema_type: Some(JsonSchemaType::Object),
                ..Default::default()
            },
            strict: false,
        });
        let mut history = user_history();
        push_call(&mut history, "c1", TOOL_DESCRIBE_NAME);
        push_text_result(
            &mut history,
            "c1",
            serde_json::to_string(&large).map_err(ctx("serialize definition"))?,
        );
        let mut request = discovery_request(&history, &[]);
        request.tools.push(large);
        let body = deferring_body(&request);
        assert_eq!(deferred_names(&body)?, ["fs_large"]);
        assert_eq!(reference_names(&body)?, ["fs_large"]);
        Ok(())
    }

    #[test]
    fn handing_over_to_agents_is_never_deferred() -> TestResult {
        let agents = [
            harw_core::turn_loop::AGENTS_CATALOG_TOOL,
            harw_core::turn_loop::AGENTS_DELEGATE_TOOL,
        ];
        let start = deferring_body(&discovery_request(&user_history(), &agents));
        for name in agents {
            let mut history = user_history();
            push_shortened(&mut history, "c1", name);
            let body = deferring_body(&discovery_request(&history, &agents));
            assert_prefix_kept(&start, &body)?;
            assert!(deferred_names(&body)?.is_empty(), "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_tool_found_twice_is_defined_once() -> TestResult {
        let mut history = user_history();
        for id in ["c1", "c2"] {
            push_discovery(
                &mut history,
                id,
                TOOL_DISCOVER_NAME,
                &serde_json::json!({
                    "tools": ["fs.read"], "next_cursor": null,
                    "described_tools": [{
                        "type": "function", "name": "fs.read", "description": "Reads a file",
                        "parameters": {
                            "type": "object",
                            "properties": {"path": {"type": "string"}},
                            "required": ["path"],
                        },
                    }],
                }),
            );
        }
        let body = deferring_body(&discovery_request(&history, &[]));
        assert_eq!(reference_names(&body)?, ["fs_read", "fs_read"]);
        assert_eq!(deferred_names(&body)?, ["fs_read"]);
        let tool = body_tools(&body)?
            .last()
            .ok_or(TestError::Missing("deferred tool"))?;
        assert_eq!(
            tool["input_schema"],
            serde_json::json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
            })
        );
        Ok(())
    }

    /// Verlauf mit einem Discovery-Ergebnis, das harw-core selbst gekappt hat
    /// und das trotzdem gültiges JSON geblieben ist.
    fn history_with_parseable_cut(
        tool: &str,
        arguments: Value,
        result: String,
    ) -> TestResult<harw_core::ConversationHistory> {
        let mut history = user_history();
        history.push_tool_call(ToolCallId::from_str("c1".to_owned()), tool, arguments);
        push_text_result(&mut history, "c1", result);
        let (history, _) = history.tail_preserving_current_turn(1024 * 1024, 4096);
        let text = history
            .to_model_messages()
            .into_iter()
            .find_map(|message| match message {
                harw_core::ModelMessage::ToolResult {
                    result:
                        ToolCallResult::Success {
                            value: Value::String(text),
                        },
                    ..
                } => Some(text),
                _ => None,
            })
            .ok_or(TestError::Missing("shortened result"))?;
        assert!(text.contains(SHORTENED_RESULT_MARKER));
        let value: Value = serde_json::from_str(&text).map_err(ctx("parse shortened result"))?;
        assert!(value.is_object());
        Ok(history)
    }

    #[test]
    fn a_shortened_result_that_still_parses_is_never_a_definition() -> TestResult {
        let long_tool = |name: &str, property: &str| {
            ToolSpec::Function(FunctionToolSpec {
                name: ToolName::new(name),
                description: "x".repeat(8 * 1024),
                parameters: JsonSchema {
                    schema_type: Some(JsonSchemaType::Object),
                    properties: Some(BTreeMap::from([(
                        property.to_owned(),
                        JsonSchema::default(),
                    )])),
                    ..Default::default()
                },
                strict: false,
            })
        };
        // The cut runs from the first description into the second one, which
        // leaves the first name with the parameters of the second tool.
        let discovered = harw_tools::discovery::ToolDiscoveryPage {
            capabilities: Vec::new(),
            tools: vec!["fs.read".to_owned(), "fs.write".to_owned()],
            next_cursor: None,
            described_tools: vec![
                long_tool("fs.read", "path"),
                long_tool("fs.write", "content"),
            ],
        };
        let start = deferring_body(&discovery_request(&user_history(), &[]));
        for (tool, arguments, result) in [
            (
                TOOL_DISCOVER_NAME,
                serde_json::json!({"query": "fs"}),
                serde_json::to_string(&discovered).map_err(ctx("serialize page"))?,
            ),
            (
                TOOL_DESCRIBE_NAME,
                serde_json::json!({"name": "fs.read"}),
                serde_json::to_string(&long_tool("fs.read", "path"))
                    .map_err(ctx("serialize definition"))?,
            ),
        ] {
            let history = history_with_parseable_cut(tool, arguments, result)?;
            let past = discovery_request(&history, &[]);
            assert_eq!(deferring_body(&past), public_body(&past), "{tool}");

            let offered = deferring_body(&discovery_request(&history, &["fs.read"]));
            assert_prefix_kept(&start, &offered)?;
            assert_eq!(deferred_names(&offered)?, ["fs_read"], "{tool}");
            assert_eq!(reference_names(&offered)?, ["fs_read"], "{tool}");
        }
        Ok(())
    }

    #[test]
    fn an_appended_hint_reaches_the_model_beside_the_reference() -> TestResult {
        let hint = "[harw-Wächter] use the tool now";
        let mut history = user_history();
        push_call(&mut history, "c1", TOOL_DISCOVER_NAME);
        push_text_result(
            &mut history,
            "c1",
            format!("{}\n\n{hint}", page(&["fs.read"], None, &["fs.read"])),
        );
        let body = deferring_body(&discovery_request(&history, &[]));
        assert_eq!(reference_names(&body)?, ["fs_read"]);
        let text = body_messages(&body)?[2]["content"][1]["text"]
            .as_str()
            .ok_or(TestError::Missing("hint text"))?;
        assert!(text.contains(hint));
        assert!(!text.contains("fs.read"));
        Ok(())
    }

    #[test]
    fn batch_text_names_only_what_the_references_lack() -> TestResult {
        let batch = serde_json::json!({
            "results": [
                {"query": "covered", "tools": ["fs.read"], "next_cursor": null},
                {"query": "paged", "tools": ["fs.read"], "next_cursor": "cursor-1"},
                {"query": "wide", "tools": ["fs.read", "fs.write"], "next_cursor": null},
                {"query": "nothing", "tools": [], "next_cursor": null},
            ],
            "described_tools": described(&["fs.read"]),
        });
        let result = parse_discovery(true, &batch.to_string())
            .ok_or(TestError::Missing("complete batch"))?;
        let loaded = result
            .loaded_tools(&BTreeSet::from(["fs.read".to_owned()]))
            .ok_or(TestError::Missing("loaded tool"))?;
        assert_eq!(loaded.names, ["fs.read"]);
        let text = loaded.text.ok_or(TestError::Missing("compact text"))?;
        let text: Value = serde_json::from_str(&text).map_err(ctx("parse compact text"))?;
        assert_eq!(
            text,
            serde_json::json!({"results": [
                {"query": "paged", "next_cursor": "cursor-1"},
                {"query": "wide", "other_matches": ["fs.write"]},
                {"query": "nothing", "matches": 0},
            ]})
        );
        Ok(())
    }

    #[test]
    fn parallel_results_stay_ahead_of_discovery_text_and_data_block() -> TestResult {
        let mut history = user_history();
        push_call(&mut history, "c1", TOOL_DISCOVER_NAME);
        push_call(&mut history, "c2", CONTEXT_LOAD_TOOL_NAME);
        push_call(&mut history, "c3", TOOL_DESCRIBE_NAME);
        push_text_result(
            &mut history,
            "c1",
            page(&["fs.read"], Some("more"), &["fs.read"]).to_string(),
        );
        push_text_result(&mut history, "c2", "loaded context".to_owned());
        push_text_result(
            &mut history,
            "c3",
            serde_json::json!({
                "type": "function", "name": "shell.exec",
                "description": "Help for shell.exec", "parameters": {"type": "object"},
            })
            .to_string(),
        );
        let mut request = discovery_request(&history, &["fs.read", "shell.exec"]);
        request.data_block = Some("DATA-BLOCK".to_owned());
        let body = deferring_body(&request);
        let public = public_body(&request);
        let messages = body_messages(&body)?;
        assert_eq!(messages.len(), 3);
        let content = messages[2]["content"]
            .as_array()
            .ok_or(TestError::Missing("content array"))?;
        let ids: Vec<Option<&str>> = content
            .iter()
            .map(|block| block["tool_use_id"].as_str())
            .collect();
        assert_eq!(ids, [Some("c1"), Some("c2"), Some("c3"), None, None]);
        assert_eq!(reference_names(&body)?, ["fs_read", "shell_exec"]);
        let public_content = &body_messages(&public)?[2]["content"];
        assert_eq!(content[1], public_content[1]);
        let text = content[3]["text"]
            .as_str()
            .ok_or(TestError::Missing("discovery text"))?;
        assert!(text.starts_with(harw_core::envelope::UNTRUSTED_BEGIN_PREFIX));
        assert!(text.contains(r#"{"next_cursor":"more"}"#));
        assert!(!text.contains("Help for"));
        assert_eq!(content[4]["text"], "DATA-BLOCK");
        Ok(())
    }

    #[test]
    fn discovery_text_is_kept_only_when_it_says_more_than_the_definitions() -> TestResult {
        let single = serde_json::json!({
            "type": "function", "name": "fs.read",
            "description": "Help for fs.read", "parameters": {"type": "object"},
        });
        let batch = serde_json::json!({
            "results": [{"query": "fs", "tools": ["fs.read"], "next_cursor": null}],
            "described_tools": described(&["fs.read"]),
        });
        for (label, tool, result, blocks) in [
            (
                "complete page",
                TOOL_DISCOVER_NAME,
                page(&["fs.read"], None, &["fs.read"]),
                1,
            ),
            ("describe", TOOL_DESCRIBE_NAME, single, 1),
            (
                "next cursor",
                TOOL_DISCOVER_NAME,
                page(&["fs.read"], Some("more"), &["fs.read"]),
                2,
            ),
            (
                "further match",
                TOOL_DISCOVER_NAME,
                page(&["fs.read", "fs.write"], None, &["fs.read"]),
                2,
            ),
            ("batch", TOOL_DISCOVER_NAME, batch, 1),
        ] {
            let mut history = user_history();
            push_discovery(&mut history, "c1", tool, &result);
            let body = deferring_body(&discovery_request(&history, &["fs.read"]));
            let content = body_messages(&body)?[2]["content"]
                .as_array()
                .ok_or(TestError::Missing("content array"))?;
            assert_eq!(content.len(), blocks, "{label}");
            assert_eq!(reference_names(&body)?, ["fs_read"], "{label}");
        }
        Ok(())
    }

    #[test]
    fn unusable_discovery_results_keep_the_plain_messages() -> TestResult {
        let complete = page(&["fs.read"], None, &["fs.read"]).to_string();
        let truncated = complete[..complete.len() / 2].to_owned();
        for (label, result) in [
            ("error", ToolCallResult::error(complete)),
            (
                "truncated",
                ToolCallResult::success(Value::String(truncated)),
            ),
            (
                "names only",
                ToolCallResult::success(Value::String(
                    serde_json::json!({"tools": ["fs.read"], "next_cursor": null}).to_string(),
                )),
            ),
            (
                "resident",
                ToolCallResult::success(Value::String(
                    page(&["ask_user"], None, &["ask_user"]).to_string(),
                )),
            ),
        ] {
            let mut history = user_history();
            push_call(&mut history, "c1", TOOL_DISCOVER_NAME);
            history.push_tool_result(ToolCallId::from_str("c1".to_owned()), result, 1);
            let request = discovery_request(&history, &["fs.read"]);
            let body = deferring_body(&request);
            let public = public_body(&request);
            assert_eq!(body["messages"], public["messages"], "{label}");
            if label == "truncated" {
                assert_eq!(deferred_names(&body)?, ["fs_read"]);
            } else {
                assert_eq!(body, public, "{label}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_reused_call_id_never_hides_another_tools_result() -> TestResult {
        let mut history = user_history();
        let result = page(&["fs.read"], None, &["fs.read"]);
        push_discovery(&mut history, "c1", TOOL_DISCOVER_NAME, &result);
        push_discovery(&mut history, "c1", CONTEXT_LOAD_TOOL_NAME, &result);
        let body = deferring_body(&discovery_request(&history, &["fs.read"]));
        assert_eq!(reference_names(&body)?, ["fs_read"]);
        assert!(body["messages"][4]["content"][0]["content"].is_string());
        Ok(())
    }

    #[test]
    fn nothing_is_deferred_without_both_discovery_tools() {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let mut request = discovery_request(&history, &["fs.read"]);
        request
            .tools
            .retain(|spec| spec.name() != TOOL_DESCRIBE_NAME);
        assert_eq!(deferring_body(&request), public_body(&request));
    }

    #[test]
    fn deferred_tools_need_a_known_model_at_the_official_host() -> TestResult {
        for model in [DEFER_MODEL, "claude-opus-5-6"] {
            assert!(supports_deferred_tools(model, OFFICIAL_URL), "{model}");
        }
        for endpoint in [
            "https://res.services.ai.azure.com/anthropic/v1/messages",
            "https://gateway.example.test/v1/messages",
            "http://127.0.0.1:1/v1/messages",
        ] {
            assert!(
                !supports_deferred_tools(DEFER_MODEL, endpoint),
                "{endpoint}"
            );
        }

        let unknown = "totally-unknown-deployment";
        assert!(!supports_deferred_tools(unknown, OFFICIAL_URL));
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let request = discovery_request(&history, &["fs.read"]);
        let body = serde_json::to_string(&build_messages_body_for(
            unknown,
            256,
            &request,
            &Discovery::default(),
        ))
        .map_err(ctx("serialize body"))?;
        assert_eq!(
            body,
            serde_json::to_string(&build_messages_body(unknown, 256, &request))
                .map_err(ctx("serialize public body"))?
        );
        assert!(!body.contains("defer_loading"));
        assert!(!body.contains("tool_reference"));
        Ok(())
    }

    #[test]
    fn signed_thinking_survives_a_discovery() -> TestResult {
        let policy = crate::replay_bounds::ReplayPolicy::Degrade;
        let provider = test_provider()?;
        let identity = harw_core::RequestIdentity {
            session: "session-a".to_owned(),
            agent: "agent-a".to_owned(),
            role: "worker".to_owned(),
        };
        let mut history = user_history();
        let request = discovery_request(&history, &[]).with_identity(identity.clone());
        let mut wire = deferring_body(&request);
        let sent = provider
            .restore_thinking(OFFICIAL_URL, DEFER_MODEL, &request, &mut wire, policy)
            .map_err(ctx("prepare first request"))?;
        let raw = serde_json::json!({"stop_reason": "tool_use", "content": [
            {"type": "thinking", "thinking": "opaque", "signature": "signature=="},
            {"type": "tool_use", "id": "toolu_1", "name": "tool_discover", "input": {}},
        ]});
        let response = provider
            .interpret_body(&request, DEFER_MODEL, &raw)
            .map_err(ctx("interpret reply"))?;
        provider
            .thinking_replay
            .remember(
                &provider.provider_id,
                OFFICIAL_URL,
                DEFER_MODEL,
                &sent,
                &response,
                &raw,
            )
            .map_err(ctx("remember reply"))?;

        push_discovery(
            &mut history,
            "toolu_1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let next = discovery_request(&history, &["fs.read"]).with_identity(identity);
        let mut wire = deferring_body(&next);
        let sent = provider
            .restore_thinking(OFFICIAL_URL, DEFER_MODEL, &next, &mut wire, policy)
            .map_err(ctx("prepare second request"))?;
        assert!(sent.replayed_thinking);
        assert_eq!(wire["messages"][1]["content"], raw["content"]);
        assert_eq!(deferred_names(&wire)?, ["fs_read"]);
        assert_eq!(reference_names(&wire)?, ["fs_read"]);
        Ok(())
    }

    fn deferring_provider(url: &str) -> TestResult<AnthropicMessagesProvider> {
        AnthropicMessagesProvider::new(
            url,
            DEFER_MODEL,
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))
    }

    /// Body, den [`ModelProvider::respond`] senden würde; ohne Netzwerk.
    async fn sent_body(
        provider: &AnthropicMessagesProvider,
        request: ModelRequest,
    ) -> TestResult<Value> {
        let (tx, rx) = std::sync::mpsc::channel();
        let result = crate::REJECT_TEST_REQUESTS
            .scope(tx, provider.respond(request))
            .await;
        assert!(matches!(result, Err(ModelError::Auth { .. })));
        let sent = rx
            .try_iter()
            .next()
            .ok_or(TestError::Missing("HTTP request"))?;
        let bytes = sent
            .body()
            .and_then(reqwest::Body::as_bytes)
            .ok_or(TestError::Missing("request body"))?;
        serde_json::from_slice(bytes).map_err(ctx("parse request body"))
    }

    fn past_discovery_request() -> ModelRequest {
        let mut history = user_history();
        push_discovery(
            &mut history,
            "c1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        push_user_turn(&mut history);
        discovery_request(&history, &[])
    }

    #[tokio::test]
    async fn respond_sends_references_to_the_official_host() -> TestResult {
        let provider = deferring_provider(OFFICIAL_URL)?;
        let body = sent_body(&provider, past_discovery_request()).await?;
        assert_eq!(reference_names(&body)?, ["fs_read"]);
        assert_eq!(deferred_names(&body)?, ["fs_read"]);
        Ok(())
    }

    #[tokio::test]
    async fn respond_sends_the_plain_body_to_a_foreign_host() -> TestResult {
        let provider = deferring_provider("https://gateway.example.test/v1/messages")?;
        let request = past_discovery_request();
        let mut expected = build_messages_body(DEFER_MODEL, DEFAULT_MAX_TOKENS, &request);
        crate::cache_strategy::apply_messages_cache_control(
            &mut expected,
            crate::cache_strategy::resolve_cache_strategy("anthropic", DEFER_MODEL, None),
        );
        let body = sent_body(&provider, request).await?;
        assert_eq!(body, expected);
        let json = body.to_string();
        assert!(!json.contains("defer_loading"));
        assert!(!json.contains("tool_reference"));
        Ok(())
    }

    #[tokio::test]
    async fn respond_restores_signed_thinking_after_a_discovery() -> TestResult {
        let policy = crate::replay_bounds::ReplayPolicy::Degrade;
        let provider = deferring_provider(OFFICIAL_URL)?;
        let identity = harw_core::RequestIdentity {
            session: "session-a".to_owned(),
            agent: "agent-a".to_owned(),
            role: "worker".to_owned(),
        };
        let mut history = user_history();
        let request = discovery_request(&history, &[]).with_identity(identity.clone());
        let mut wire = deferring_body(&request);
        let sent = provider
            .restore_thinking(OFFICIAL_URL, DEFER_MODEL, &request, &mut wire, policy)
            .map_err(ctx("prepare first request"))?;
        let raw = serde_json::json!({"stop_reason": "tool_use", "content": [
            {"type": "thinking", "thinking": "opaque", "signature": "signature=="},
            {"type": "tool_use", "id": "toolu_1", "name": "tool_discover", "input": {}},
        ]});
        let response = provider
            .interpret_body(&request, DEFER_MODEL, &raw)
            .map_err(ctx("interpret reply"))?;
        provider
            .thinking_replay
            .remember(
                &provider.provider_id,
                OFFICIAL_URL,
                DEFER_MODEL,
                &sent,
                &response,
                &raw,
            )
            .map_err(ctx("remember reply"))?;

        push_discovery(
            &mut history,
            "toolu_1",
            TOOL_DISCOVER_NAME,
            &page(&["fs.read"], None, &["fs.read"]),
        );
        let next = discovery_request(&history, &["fs.read"]).with_identity(identity);
        let body = sent_body(&provider, next).await?;
        assert_eq!(
            body["messages"][1]["content"][0]["signature"],
            "signature=="
        );
        assert!(body["thinking"]["block_binding"].is_object());
        assert_eq!(reference_names(&body)?, ["fs_read"]);
        assert_eq!(deferred_names(&body)?, ["fs_read"]);
        Ok(())
    }

    /// Alle Wire-Namen unter `tools`.
    fn tool_names(body: &Value) -> TestResult<Vec<&str>> {
        Ok(body_tools(body)?
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect())
    }

    #[tokio::test]
    async fn respond_failover_to_a_foreign_host_sends_the_plain_body() -> TestResult {
        let gateway = "https://gateway.example.test";
        let mut auth = harw_config::AuthConfig::default();
        auth.credential_pool.insert(
            "anthropic".to_owned(),
            vec![harw_config::CredentialEntry {
                secret: "env:HARW_TEST_FAILOVER_KEY"
                    .parse()
                    .map_err(ctx("valid secret ref"))?,
                label: None,
                priority: 0,
                base_url: Some(gateway.to_owned()),
            }],
        );
        let env_layer = BTreeMap::from([(
            "HARW_TEST_FAILOVER_KEY".to_owned(),
            "sk-failover".to_owned(),
        )]);
        let pool = crate::credential_pool::CredentialPool::from_auth_config(
            &auth,
            "anthropic",
            crate::SecretSources {
                env_layer: &env_layer,
                resolver: None,
                home: None,
                endpoint: None,
            },
            |secret| Ok(AnthropicCredential::ApiKey(secret)),
        )
        .map_err(ctx("resolve pool"))?
        .ok_or(TestError::Missing("pool"))?
        .prepend_primary(
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
            "anthropic#primary".to_owned(),
        );
        let mut provider = deferring_provider(OFFICIAL_URL)?;
        provider.configure_credential_pool(Some(pool));

        let request = past_discovery_request();
        let (tx, rx) = std::sync::mpsc::channel();
        let result = crate::REJECT_TEST_REQUESTS
            .scope(tx, provider.respond(request.clone()))
            .await;
        assert!(matches!(result, Err(ModelError::Auth { .. })));
        let sent: Vec<reqwest::Request> = rx.try_iter().collect();
        let [first, second] = sent.as_slice() else {
            return Err(TestError::Unexpected(format!(
                "expected two attempts, got {}",
                sent.len()
            )));
        };
        assert_eq!(first.url().as_str(), OFFICIAL_URL);
        assert_eq!(second.url().as_str(), anthropic_messages_url(gateway));
        let parse = |sent: &reqwest::Request| -> TestResult<Value> {
            let bytes = sent
                .body()
                .and_then(reqwest::Body::as_bytes)
                .ok_or(TestError::Missing("request body"))?;
            serde_json::from_slice(bytes).map_err(ctx("parse request body"))
        };
        let first = parse(first)?;
        assert_eq!(deferred_names(&first)?, ["fs_read"]);
        assert_eq!(reference_names(&first)?, ["fs_read"]);

        let second = parse(second)?;
        let json = second.to_string();
        assert!(!json.contains("defer_loading"));
        assert!(!json.contains("tool_reference"));
        assert!(!tool_names(&second)?.contains(&"fs_read"));
        // Nichts aus dem ersten Versuch bleibt am Request hängen.
        let mut expected = build_messages_body(DEFER_MODEL, DEFAULT_MAX_TOKENS, &request);
        crate::cache_strategy::apply_messages_cache_control(
            &mut expected,
            crate::cache_strategy::resolve_cache_strategy("anthropic", DEFER_MODEL, None),
        );
        assert_eq!(second, expected);
        Ok(())
    }

    #[tokio::test]
    async fn deferring_follows_the_model_of_the_request() -> TestResult {
        let unknown = "totally-unknown-deployment";

        let provider = deferring_provider(OFFICIAL_URL)?;
        let mut request = past_discovery_request();
        request.model_id = Some(unknown.into());
        let body = sent_body(&provider, request).await?;
        assert_eq!(body["model"], unknown);
        let json = body.to_string();
        assert!(!json.contains("defer_loading"));
        assert!(!json.contains("tool_reference"));
        assert!(!tool_names(&body)?.contains(&"fs_read"));

        let provider = AnthropicMessagesProvider::new(
            OFFICIAL_URL,
            unknown,
            AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
        )
        .map_err(ctx("AnthropicMessagesProvider::new"))?;
        let mut request = past_discovery_request();
        request.model_id = Some(DEFER_MODEL.into());
        let body = sent_body(&provider, request).await?;
        assert_eq!(body["model"], DEFER_MODEL);
        assert_eq!(deferred_names(&body)?, ["fs_read"]);
        assert_eq!(reference_names(&body)?, ["fs_read"]);
        Ok(())
    }

    #[tokio::test]
    async fn models_known_only_to_the_capability_table_defer() -> TestResult {
        let provider = deferring_provider(OFFICIAL_URL)?;
        for model in ["claude-opus-5", "claude-sonnet-5", "claude-haiku-4-5"] {
            assert!(
                !crate::anthropic_caps::has_preserved_thinking(model),
                "{model}"
            );
            let mut request = past_discovery_request();
            request.model_id = Some(model.into());
            let body = sent_body(&provider, request).await?;
            assert_eq!(body["model"], model);
            assert_eq!(deferred_names(&body)?, ["fs_read"], "{model}");
            assert_eq!(reference_names(&body)?, ["fs_read"], "{model}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_limit_holds_streamed_and_not_streamed_for_a_dated_id() -> TestResult {
        let provider = test_provider()?;
        for stream in [None, Some(harw_core::StreamSink::new(|_| {}))] {
            let streaming = stream.is_some();
            let mut request = request_with_ids(Some("claude-opus-5-6-20260801"), None)
                .with_max_output_tokens(Some(136_192));
            request.stream = stream;
            let body = sent_body(&provider, request).await?;
            assert_eq!(body["max_tokens"], 128_000, "stream {streaming}");
            assert_eq!(body["model"], "claude-opus-5-6-20260801");
            assert_eq!(body["stream"] == true, streaming);
        }
        Ok(())
    }

    #[tokio::test]
    async fn locally_bound_models_send_nothing_new_to_the_official_host() -> TestResult {
        let policy = crate::replay_bounds::ReplayPolicy::Degrade;
        assert!(!supports_deferred_tools("claude-opus-4-1", OFFICIAL_URL));
        for model in ["my-claude-deployment", "claude-opus-5-6-20260801"] {
            assert!(!supports_deferred_tools(model, OFFICIAL_URL), "{model}");
            let provider = AnthropicMessagesProvider::new(
                OFFICIAL_URL,
                model,
                AnthropicCredential::ApiKey(SecretString::new("sk-secret".into())),
            )
            .map_err(ctx("AnthropicMessagesProvider::new"))?;
            let identity = harw_core::RequestIdentity {
                session: "session-a".to_owned(),
                agent: "agent-a".to_owned(),
                role: "worker".to_owned(),
            };
            let mut history = user_history();
            let request = discovery_request(&history, &[]).with_identity(identity.clone());
            let mut wire = build_messages_body(model, DEFAULT_MAX_TOKENS, &request);
            let sent = provider
                .restore_thinking(OFFICIAL_URL, model, &request, &mut wire, policy)
                .map_err(ctx("prepare first request"))?;
            let raw = serde_json::json!({"stop_reason": "tool_use", "content": [
                {"type": "thinking", "thinking": "opaque", "signature": "signature=="},
                {"type": "tool_use", "id": "toolu_1", "name": "tool_discover", "input": {}},
            ]});
            let response = provider
                .interpret_body(&request, model, &raw)
                .map_err(ctx("interpret reply"))?;
            provider
                .thinking_replay
                .remember(
                    &provider.provider_id,
                    OFFICIAL_URL,
                    model,
                    &sent,
                    &response,
                    &raw,
                )
                .map_err(ctx("remember reply"))?;

            push_discovery(
                &mut history,
                "toolu_1",
                TOOL_DISCOVER_NAME,
                &page(&["fs.read"], None, &["fs.read"]),
            );
            let next = discovery_request(&history, &[]).with_identity(identity);
            let (tx, rx) = std::sync::mpsc::channel();
            let result = crate::REJECT_TEST_REQUESTS
                .scope(tx, provider.respond(next))
                .await;
            assert!(matches!(result, Err(ModelError::Auth { .. })));
            let sent = rx
                .try_iter()
                .next()
                .ok_or(TestError::Missing("HTTP request"))?;
            assert!(
                !sent
                    .headers()
                    .get_all("anthropic-beta")
                    .iter()
                    .any(|value| value
                        .to_str()
                        .is_ok_and(|betas| betas.contains(THINKING_BINDING_BETA))),
                "{model}"
            );
            let bytes = sent
                .body()
                .and_then(reqwest::Body::as_bytes)
                .ok_or(TestError::Missing("request body"))?;
            let body: Value = serde_json::from_slice(bytes).map_err(ctx("parse request body"))?;
            assert_eq!(
                body["messages"][1]["content"][0]["signature"], "signature==",
                "{model}"
            );
            assert!(body.get("thinking").is_none(), "{model}");
            let json = body.to_string();
            assert!(!json.contains("defer_loading"), "{model}");
            assert!(!json.contains("tool_reference"), "{model}");
        }
        Ok(())
    }

    #[test]
    fn minimal_effort_keeps_adaptive_thinking_without_an_effort_level() {
        let request = request_with_effort(Some(harw_types::ReasoningEffort::Minimal));
        let body = build_messages_body("claude-opus-5", 256, &request);
        assert_eq!(body["thinking"], serde_json::json!({"type": "adaptive"}));
        assert!(body.get("output_config").is_none());
    }
}
