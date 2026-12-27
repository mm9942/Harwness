//! Ein Modell ausprobieren: genau eine kurze Anfrage.
//!
//! # Regel
//! Die Anfrage geht nur auf ausdrücklichen Wunsch hinaus, denn sie kann Geld
//! kosten. Sie wird nie wiederholt. Eine Zeitüberschreitung heißt „Ausgang
//! unbekannt“, nicht „hat nichts gekostet“. Texte des Anbieters erscheinen
//! nirgends, auch nicht in Fehlern.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use harw_config::{ModelRef, ResolvedConfig, provider_is_logged_in};
use harw_core::history::ConversationHistory;
use harw_core::model::StopReason;
use harw_core::{ModelError, ModelRequest};
use harw_extension_api::LoadedInstructions;
use harw_operations::{OpContext, OpError};
use harw_provider_http::{
    CHATGPT_PLAN_API, HttpProviderError, SecretResolver, build_exact_backend,
    one_shot_effective_endpoint,
};
use harw_types::{ModelId, ProviderId, TokenUsage};
use serde_json::{Value, json};

use super::state::State;
use super::types::{Blocked, model_json, model_text};

/// Obergrenze der Antwort. Sie zu erreichen ist ein Erfolg.
const MAX_OUTPUT_TOKENS: u32 = 16;
const TIMEOUT: Duration = Duration::from_secs(30);
const PROMPT: &str = "Reply with the single word: ok";

/// Eine einzelne Testanfrage.
#[derive(Clone, Copy)]
pub struct ModelTestCall<'a> {
    pub target: &'a ModelRef,
    /// Aufgelöste Konfiguration mit Anbieter und Zugangsverweis.
    pub config: &'a ResolvedConfig,
    pub max_output_tokens: u32,
}

/// Antwort auf eine [`ModelTestCall`], ohne ihren Text.
#[derive(Debug, Clone, Default)]
pub struct ModelTestReply {
    pub usage: TokenUsage,
    /// Die Antwort kam, ist aber nicht brauchbar, etwa verweigert oder
    /// abgebrochen. Der Verbrauch gilt trotzdem.
    pub failure: Option<ModelTestFailure>,
}

/// Warum ein Test nicht gelang. Trägt nie Text des Anbieters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTestFailure {
    Auth,
    /// Der hinterlegte Zugang ließ sich nicht lesen; nichts gesendet.
    Credential,
    Quota,
    RateLimited {
        secs: u64,
    },
    /// Ausgang unbekannt: die Anfrage kann verarbeitet und berechnet sein.
    Timeout,
    Refused,
    /// Dieser Zugangsweg erlaubt keine einzelne Testanfrage; nichts gesendet.
    Unsupported,
    Unreachable,
    Failed,
}

impl ModelTestFailure {
    /// Stabiler Schlüssel für JSON.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::Credential => "credential",
            Self::Quota => "quota",
            Self::RateLimited { .. } => "rate_limited",
            Self::Timeout => "timeout",
            Self::Refused => "refused",
            Self::Unsupported => "unsupported",
            Self::Unreachable => "unreachable",
            Self::Failed => "failed",
        }
    }

    fn text(self) -> String {
        match self {
            Self::Auth => "Anmeldung fehlgeschlagen".to_owned(),
            Self::Credential => "Der hinterlegte Zugang ist hier nicht lesbar; nichts gesendet. \
                 Im Terminal: harw model test"
                .to_owned(),
            Self::Quota => "Kontingent erschöpft".to_owned(),
            Self::RateLimited { secs } => {
                format!("Zu viele Anfragen; frühestens in {secs} s erneut")
            }
            Self::Timeout => {
                "Zeit überschritten; Ausgang unbekannt, die Anfrage kann gekostet haben".to_owned()
            }
            Self::Refused => "Das Modell hat die Antwort verweigert".to_owned(),
            Self::Unsupported => {
                "Dieser Zugangsweg erlaubt keinen Test; nichts gesendet".to_owned()
            }
            Self::Unreachable => "Der Anbieter ist nicht erreichbar".to_owned(),
            Self::Failed => {
                "Die Anfrage ist fehlgeschlagen; ob sie etwas gekostet hat, ist unbekannt"
                    .to_owned()
            }
        }
    }
}

/// Future eines [`ModelTestBackend`].
pub type ModelTestFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ModelTestReply, ModelTestFailure>> + Send + 'a>>;

/// Sendet eine Testanfrage. In Tests steht hier eine Attrappe.
pub trait ModelTestBackend: Send + Sync {
    /// Sendet `call` höchstens einmal.
    fn send<'a>(&'a self, call: ModelTestCall<'a>) -> ModelTestFuture<'a>;
}

/// Form, in der ein [`ModelTestBackend`] in der `ServiceMap` steht.
pub type SharedModelTestBackend = Arc<dyn ModelTestBackend>;

/// [`ModelTestBackend`] für den Betrieb: spricht genau den gewählten Anbieter
/// an, ohne Ausweichen und ohne Wiederholung.
pub struct ExactModelTest {
    home: PathBuf,
    resolver: Option<Arc<dyn SecretResolver + Send + Sync>>,
}

impl ExactModelTest {
    /// `home` ist der gebundene Root-Space für `file:`-Verweise, `resolver`
    /// löst `secrets:`-Verweise auf.
    #[must_use]
    pub fn new(home: PathBuf, resolver: Option<Arc<dyn SecretResolver + Send + Sync>>) -> Self {
        Self { home, resolver }
    }
}

impl ModelTestBackend for ExactModelTest {
    fn send<'a>(&'a self, call: ModelTestCall<'a>) -> ModelTestFuture<'a> {
        let mut config = call.config.clone();
        config.harness.default_provider = Some(call.target.provider.clone());
        config.harness.default_model = Some(call.target.id.clone());
        // Vor dem ersten `.await` auflösen: der Resolver wird so nicht über
        // einen Suspend-Punkt hinweg geborgt.
        let resolver = self
            .resolver
            .as_deref()
            .map(|resolver| resolver as &dyn SecretResolver);
        let backend =
            build_exact_backend(&config, &call.target.provider, &self.home, resolver, None)
                .map_err(|error| build_failure(&error));

        let mut history = ConversationHistory::new();
        history.push_user_text(PROMPT);
        let request = ModelRequest::new(
            LoadedInstructions::default(),
            Vec::new(),
            history,
            Vec::new(),
        )
        .with_provider_id(Some(ProviderId::from(call.target.provider.as_str())))
        .with_model_id(Some(ModelId::from(call.target.id.as_str())))
        .with_max_output_tokens(Some(call.max_output_tokens));

        Box::pin(async move {
            let backend = backend?;
            match tokio::time::timeout(TIMEOUT, backend.respond(request)).await {
                Err(_) => Err(ModelTestFailure::Timeout),
                Ok(Err(error)) => Err(call_failure(&error)),
                Ok(Ok(response)) => Ok(ModelTestReply {
                    failure: stop_failure(&response.stop),
                    usage: response.usage,
                }),
            }
        })
    }
}

/// Fehler beim Aufbau; gesendet wurde noch nichts.
fn build_failure(error: &HttpProviderError) -> ModelTestFailure {
    match error {
        HttpProviderError::UnresolvedCredential { .. }
        | HttpProviderError::UnsupportedCredentialReference { .. }
        | HttpProviderError::MissingEnv { .. } => ModelTestFailure::Credential,
        _ => ModelTestFailure::Failed,
    }
}

/// Ob das Ende der Antwort gegen einen gelungenen Test spricht.
fn stop_failure(stop: &StopReason) -> Option<ModelTestFailure> {
    match stop {
        StopReason::Refusal { .. } | StopReason::ContentFilter => Some(ModelTestFailure::Refused),
        StopReason::StreamInterrupted
        | StopReason::StreamTransportInterrupted
        | StopReason::IncompleteUnknown => Some(ModelTestFailure::Failed),
        _ => None,
    }
}

fn call_failure(error: &ModelError) -> ModelTestFailure {
    match error {
        ModelError::Auth { .. } => ModelTestFailure::Auth,
        ModelError::QuotaExceeded { .. } => ModelTestFailure::Quota,
        ModelError::RateLimited {
            retry_after_secs, ..
        } => ModelTestFailure::RateLimited {
            secs: *retry_after_secs,
        },
        ModelError::Timeout { .. } => ModelTestFailure::Timeout,
        ModelError::Refusal { .. } => ModelTestFailure::Refused,
        ModelError::Transient { status: None, .. } => ModelTestFailure::Unreachable,
        _ => ModelTestFailure::Failed,
    }
}

/// Verbrauch eines Tests. Was der Anbieter nicht meldet, bleibt `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelTestUsage {
    pub input: u64,
    pub output: u64,
    pub reasoning: Option<u64>,
    pub cached: Option<u64>,
    pub cache_write: Option<u64>,
}

impl ModelTestUsage {
    /// `None`, wenn alle Zähler null sind: dann hat der Anbieter nichts
    /// gemeldet.
    fn reported(usage: &TokenUsage) -> Option<Self> {
        let counts = [
            Some(usage.input_tokens),
            Some(usage.output_tokens),
            usage.reasoning_tokens,
            usage.cached_tokens,
            usage.cache_write_tokens,
        ];
        counts
            .into_iter()
            .flatten()
            .any(|count| count > 0)
            .then_some(Self {
                input: usage.input_tokens,
                output: usage.output_tokens,
                reasoning: usage.reasoning_tokens,
                cached: usage.cached_tokens,
                cache_write: usage.cache_write_tokens,
            })
    }
}

/// Ergebnis eines Modelltests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTestResult {
    pub target: ModelRef,
    /// `Ok`: das Modell hat geantwortet.
    pub outcome: Result<(), ModelTestFailure>,
    pub duration_ms: u64,
    /// `None`: kein Verbrauch gemeldet.
    pub usage: Option<ModelTestUsage>,
}

impl ModelTestResult {
    /// Strukturierte Fassung für Aufrufer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let retry_after_secs = match self.outcome {
            Err(ModelTestFailure::RateLimited { secs }) => Some(secs),
            _ => None,
        };
        json!({
            "model": model_json(&self.target),
            "outcome": self.outcome.map_or_else(ModelTestFailure::key, |()| "answered"),
            "retry_after_secs": retry_after_secs,
            "duration_ms": self.duration_ms,
            "usage": self.usage.map(|usage| json!({
                "input": usage.input,
                "output": usage.output,
                "reasoning": usage.reasoning,
                "cached": usage.cached,
                "cache_write": usage.cache_write,
            })),
        })
    }

    /// Einzeilige Zusammenfassung.
    #[must_use]
    pub fn to_text(&self) -> String {
        let outcome = self
            .outcome
            .map_or_else(ModelTestFailure::text, |()| "antwortet".to_owned());
        let usage = self.usage.map_or_else(
            || "Verbrauch nicht gemeldet".to_owned(),
            |usage| {
                format!(
                    "{} Token Eingabe, {} Token Ausgabe",
                    usage.input, usage.output
                )
            },
        );
        format!(
            "{}: {outcome} ({} ms; {usage})",
            model_text(&self.target),
            self.duration_ms
        )
    }
}

/// Das festgelegte Testmodell des Anbieters. `None`: keines festgelegt; der
/// Aufrufer muss dann eines wählen lassen.
///
/// # Errors
/// Wie [`super::plan`].
pub fn test_target(ctx: &OpContext, provider: &str) -> Result<Option<ModelRef>, OpError> {
    super::refuse_model(ctx)?;
    let state = State::load(ctx)?;
    state.provider(provider)?;
    Ok(state
        .rules(provider)
        .test_model
        .map(|id| ModelRef::new(provider, id)))
}

/// Schickt genau eine kurze Anfrage an `target`. Nur auf ausdrücklichen Wunsch
/// aufrufen: sie kann Geld kosten.
///
/// Ein erreichter Anbieter, der ablehnt, ist kein Fehler dieser Funktion,
/// sondern steht in [`ModelTestResult::outcome`].
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein Testdienst, kein gebundenes Home, oder der
///   Aufrufer ist das Sprachmodell.
/// - [`OpError::InvalidArguments`]: unbekannter oder ausgeschalteter Anbieter,
///   unbekanntes Modell.
/// - [`OpError::Execution`]: nicht angemeldet, Modell abgeschaltet oder
///   Konfiguration nicht lesbar. In keinem dieser Fälle wurde gesendet.
pub async fn test_model(ctx: &OpContext, target: &ModelRef) -> Result<ModelTestResult, OpError> {
    super::refuse_model(ctx)?;
    let backend = ctx.service::<SharedModelTestBackend>().ok_or_else(|| {
        OpError::NotAvailable("Modelltests sind hier nicht verfügbar; nichts gesendet".to_owned())
    })?;
    let state = State::load(ctx)?;
    state.require_known(target)?;
    let provider = state.provider(&target.provider)?;
    if !provider.enabled {
        return Err(OpError::InvalidArguments(format!(
            "Anbieter '{}' ist ausgeschaltet",
            target.provider
        )));
    }
    if !provider_is_logged_in(&state.config, &provider.name) {
        return Err(OpError::Execution(
            Blocked::NotLoggedIn(provider.name.clone()).text(),
        ));
    }
    if let Err(retired) = super::draft::lifecycle_of(provider, &target.id) {
        return Err(OpError::Execution(retired.text()));
    }
    // Abo-Zugänge erlauben keine einzelne Anfrage ohne Konto-Freigabe.
    if provider.api == CHATGPT_PLAN_API || one_shot_effective_endpoint(provider).is_err() {
        return Ok(ModelTestResult {
            target: target.clone(),
            outcome: Err(ModelTestFailure::Unsupported),
            duration_ms: 0,
            usage: None,
        });
    }

    let started = Instant::now();
    let reply = backend
        .send(ModelTestCall {
            target,
            config: &state.config,
            max_output_tokens: MAX_OUTPUT_TOKENS,
        })
        .await;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (outcome, usage) = match reply {
        Ok(reply) => (
            reply.failure.map_or(Ok(()), Err),
            ModelTestUsage::reported(&reply.usage),
        ),
        Err(failure) => (Err(failure), None),
    };
    Ok(ModelTestResult {
        target: target.clone(),
        outcome,
        duration_ms,
        usage,
    })
}
