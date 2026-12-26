//! Fehlertyp der HTTP-Provider-Brücke.
//!
//! Handgeschriebener Error-Enum (kein `anyhow`/`thiserror`) für
//! `harw-provider-http`. Deckt fehlende Defaults, unauflösbare Credentials,
//! HTTP-Transportfehler, Decode-Fehler und API-Fehlerantworten ab. Siehe
//! Brief "harw-provider-http" §3.
//!
//! ## W4a / A-OAI: Klassifikation in den `ModelError`-Vertrag
//! [`model_error_for_status`] und [`model_error_for_transport`] übersetzen
//! HTTP-Status bzw. `reqwest`-Transportfehler in die W3-Varianten von
//! [`harw_core::ModelError`] (`Transient`, `Auth`, `QuotaExceeded`,
//! `ContextLength`, `ImageLimit`, `Timeout`, `Truncated`). Nur `Transient`/`Timeout` sind
//! laut [`harw_core::ModelError::is_retryable`] wiederholbar; Kontingent-,
//! Auth-, Kontextlängen- und Bild-Limit-Fehler werden deshalb bewusst **nicht** als
//! `Transient` gemeldet. Alle Meldungen laufen über
//! [`HttpProviderError::remote_response`] und enthalten nie den Roh-Body.

use harw_core::ModelError;
use std::fmt;

/// Bequemer Ergebnistyp der HTTP-Provider-Brücke.
pub type HttpProviderResult<T> = Result<T, HttpProviderError>;

/// Fehler der HTTP-Provider-Brücke zwischen `harw-provider` und
/// `harw_core::ModelProvider`.
///
/// # Description
/// Jede Variante trägt genug Kontext, um die Ursache ohne Blick in den
/// Quellcode zu verstehen. `Http` wickelt Transportfehler von `reqwest`,
/// `Api` transportiert eine nicht-erfolgreiche HTTP-Antwort mit Status und
/// Body. Der Body wird niemals über [`Display`] oder [`Debug`] ausgegeben.
pub enum HttpProviderError {
    /// Die Provider-Menge für den Router ist leer.
    EmptyProviderSet,
    /// Der konfigurierte Default-Provider ist in der Provider-Menge nicht
    /// vorhanden.
    DefaultProviderNotFound {
        /// Konfigurierte Provider-ID.
        name: String,
    },
    /// Ein für die Konstruktion nötiger Default fehlt in der Konfiguration.
    MissingDefault {
        /// Was fehlt, z. B. `"default_provider"` oder `"default_model"`.
        what: String,
    },
    /// Eine `SecretRef` konnte nicht zu einem Klartext-Wert aufgelöst werden.
    UnresolvedCredential {
        /// Kanonische Referenz-Form (z. B. `"env:OPENAI_API_KEY"`).
        reference: String,
        /// Grund des Fehlschlags (Variablen-/Datei-Fehler oder "unsupported").
        reason: String,
    },
    /// Eine `secrets:`-Referenz wurde ohne injizierten `SecretResolver`
    /// aufgelöst (`keyring:` wird direkt über den System-Schlüsselbund
    /// aufgelöst).
    ///
    /// Die Referenz wird zur Diagnose mitgeführt, aber nicht ausgegeben: Sie
    /// kann neben dem Namen des Resolvers auch sensible Metadaten enthalten.
    UnsupportedCredentialReference { reference: String },
    /// Eine für den Provider nötige Umgebungsvariable ist nicht gesetzt.
    MissingEnv {
        /// Name der fehlenden Variable, z. B. `"ANTHROPIC_FOUNDRY_API_KEY"`.
        var: String,
    },
    /// Transportfehler aus `reqwest`.
    Http(reqwest::Error),
    /// Der geteilte `reqwest::Client` (TLS-Backend + Redirect-Policy) konnte
    /// nicht gebaut werden.
    ///
    /// Getrennt von [`Self::Http`]: dieser Fehler entsteht einmalig beim
    /// Aufbau des Clients in [`crate::http_client`], bevor irgendein Request
    /// unterwegs ist — kein Transportfehler eines laufenden Requests.
    ClientBuild(reqwest::Error),
    /// Antwort konnte nicht in das erwartete Schema dekodiert werden.
    Decode(String),
    /// Nicht-erfolgreiche API-Antwort.
    Api {
        /// HTTP-Statuscode.
        status: u16,
        /// Roher Antwort-Body (für Diagnose).
        body: String,
    },
    /// Eine nicht-erfolgreiche Remote-Antwort ohne Roh-Body.
    ///
    /// `message` darf nur eine bereits bereinigte, begrenzte Diagnose sein;
    /// [`Self::remote_response`] bietet dafür den sicheren Konstruktionspfad.
    RemoteResponse {
        /// HTTP-Statuscode.
        status: u16,
        /// Begrenzte Request-ID des Gateways, sofern vorhanden.
        request_id: Option<String>,
        /// Bereinigte Provider-Diagnose, sofern vorhanden.
        message: Option<String>,
    },
    /// Der Provider hat HTTP 429 zurückgegeben (Rate-Limit überschritten).
    ///
    /// `retry_after` ist die empfohlene Wartezeit (aus `Retry-After`-Header
    /// oder Body-Regex `(?i)wait\s+(\d+)\s+seconds` extrahiert, Fallback 30 s).
    RateLimited {
        /// Empfohlene Wartezeit.
        retry_after: std::time::Duration,
        /// Rohtext der Fehlermeldung.
        message: String,
    },
    /// Der Warte-Timer zwischen zwei Wiederholungsversuchen konnte nicht
    /// gestartet werden (W4a / A-OAI, [`crate::retry::ThreadSleeper`]).
    TimerUnavailable {
        /// Statische, inhaltsfreie Begründung.
        reason: String,
    },
}

impl fmt::Display for HttpProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyProviderSet => {
                write!(f, "cannot construct provider router: provider set is empty")
            }
            Self::DefaultProviderNotFound { name } => write!(
                f,
                "cannot construct provider router: configured default provider not found: {name}"
            ),
            Self::MissingDefault { what } => {
                write!(f, "missing required configuration default: {what}")
            }
            Self::UnresolvedCredential { reference, reason } => {
                write!(f, "could not resolve credential '{reference}': {reason}")
            }
            Self::UnsupportedCredentialReference { .. } => {
                write!(
                    f,
                    "unsupported credential reference: secrets: requires an injected \
                     SecretResolver (use a *_with_resolver constructor) or use env:/file:/keyring:"
                )
            }
            Self::MissingEnv { var } => {
                write!(f, "required environment variable not set: {var}")
            }
            Self::Http(error) => write!(f, "HTTP transport failed: {error}"),
            Self::ClientBuild(error) => write!(f, "failed to build HTTP client: {error}"),
            Self::Decode(reason) => write!(f, "failed to decode provider response: {reason}"),
            Self::Api { status, body } => {
                let _ = body;
                write!(f, "provider returned HTTP {status}")
            }
            Self::RemoteResponse {
                status,
                request_id,
                message,
            } => {
                write!(f, "provider returned HTTP {status}")?;
                if let Some(request_id) = request_id.as_deref().filter(|id| !id.is_empty())
                    && let Some(request_id) = sanitize_diagnostic(request_id)
                {
                    write!(f, " (request_id: {request_id})")?;
                }
                if let Some(message) = message.as_deref().and_then(sanitize_diagnostic) {
                    write!(f, ": {message}")?;
                }
                Ok(())
            }
            Self::RateLimited {
                retry_after,
                message,
            } => {
                write!(
                    f,
                    "rate limited by provider — retry after {}s: {message}",
                    retry_after.as_secs()
                )
            }
            Self::TimerUnavailable { reason } => {
                write!(f, "retry backoff timer unavailable: {reason}")
            }
        }
    }
}

impl HttpProviderError {
    /// Creates a remote-response error from an untrusted response body.
    ///
    /// Only documented JSON message fields are retained; arbitrary response
    /// bodies, echoed prompts, and HTML are discarded.
    ///
    /// Carries the body an `error.type` (Anthropic: `rate_limit_error`,
    /// `overloaded_error`, …; OpenAI: `invalid_request_error`, …), it is put
    /// in front of the message (`rate_limit_error: …`). Anthropic's 429 often
    /// only says `"message": "Error"` — without the type the user could not
    /// tell a rate limit from anything else.
    pub fn remote_response(status: u16, request_id: Option<String>, body: &str) -> Self {
        let message = serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|value| {
                let message = value
                    .pointer("/error/message")
                    .or_else(|| value.get("message"))
                    .or_else(|| value.pointer("/error/detail"))
                    // xAI/Azure-Foundry: {"code":"…","error":"Text"} bzw. {"detail":"…"}
                    .or_else(|| value.get("error").filter(|v| v.is_string()))
                    .or_else(|| value.get("detail"))
                    .or_else(|| value.pointer("/error/code"))
                    .or_else(|| value.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .and_then(sanitize_diagnostic);
                let error_type = value
                    .pointer("/error/type")
                    .and_then(serde_json::Value::as_str)
                    .and_then(sanitize_diagnostic);
                match (error_type, message) {
                    (Some(error_type), Some(message)) if !message.starts_with(&error_type) => {
                        sanitize_diagnostic(&format!("{error_type}: {message}"))
                    }
                    (_, Some(message)) => Some(message),
                    (Some(error_type), None) => Some(error_type),
                    (None, None) => None,
                }
            });
        Self::RemoteResponse {
            status,
            request_id: request_id.and_then(|id| sanitize_diagnostic(&id)),
            message,
        }
    }
}

fn sanitize_diagnostic(value: &str) -> Option<String> {
    const MAX_DIAGNOSTIC_CHARS: usize = 512;
    let mut sanitized = String::with_capacity(value.len().min(MAX_DIAGNOSTIC_CHARS));
    let mut previous_was_whitespace = false;
    for character in value.chars().take(MAX_DIAGNOSTIC_CHARS) {
        if character.is_control() || character.is_whitespace() {
            if !previous_was_whitespace {
                sanitized.push(' ');
                previous_was_whitespace = true;
            }
        } else {
            sanitized.push(character);
            previous_was_whitespace = false;
        }
    }
    let sanitized = sanitized.trim();
    (!sanitized.is_empty()).then(|| sanitized.to_owned())
}

pub(crate) const MAX_REFUSAL_DETAIL_CHARS: usize = 240;

/// Bounded plain-text detail for a typed refusal, never a raw response body.
pub(crate) fn sanitize_refusal_detail(value: &str) -> Option<String> {
    let display: String = value
        .chars()
        .take(MAX_REFUSAL_DETAIL_CHARS)
        .filter(|character| {
            !matches!(
                character,
                '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        })
        .collect();
    sanitize_diagnostic(&display)
}

/// Fehlercodes im OpenAI-Fehlerobjekt (`error.code`/`error.type`), die ein
/// erschöpftes Kontingent statt eines kurzfristigen Rate-Limits melden.
const QUOTA_ERROR_CODES: &[&str] = &[
    "insufficient_quota",
    "billing_hard_limit_reached",
    "billing_not_active",
    "quota_exceeded",
];

/// Fehlercodes, die eine zu lange Eingabe melden.
const CONTEXT_LENGTH_ERROR_CODES: &[&str] = &["context_length_exceeded", "string_above_max_length"];

/// Meldungsfragmente (ASCII-kleingeschrieben), an denen die gängigen Provider
/// eine zu lange Eingabe erkennen lassen, auch wenn kein strukturierter
/// Fehlercode mitkommt.
///
/// Abgedeckt: Anthropic (`prompt is too long`, `input length and max_tokens
/// exceed context limit`), OpenAI/Azure (`maximum context length`,
/// `context_length_exceeded`), vLLM (`This model's maximum context length`),
/// diverse OpenAI-kompatible Gateways (`exceeds the maximum number of
/// tokens`, `too many tokens`, `exceed context limit`).
const CONTEXT_LENGTH_MESSAGE_PATTERNS: &[&str] = &[
    "context length",
    "prompt is too long",
    "exceed context limit",
    "exceeds context limit",
    "input length and `max_tokens` exceed",
    "input length and max_tokens exceed",
    "maximum context length",
    "this model's maximum context length",
    "exceeds the maximum number of tokens",
    "context_length_exceeded",
    "too many tokens",
];

/// `true`, wenn `text` eine der bekannten Kontextlängen-Meldungen enthält.
///
/// # Description
/// Vergleich ASCII-case-insensitiv auf Teilstrings aus
/// [`CONTEXT_LENGTH_MESSAGE_PATTERNS`]. Wird von
/// [`model_error_for_status`] auf die bereinigte Diagnose **und** den
/// Roh-Body angewandt (der Roh-Body wird dabei nur gelesen, nie
/// zurückgegeben) — manche Gateways liefern die Meldung außerhalb der
/// dokumentierten JSON-Felder.
///
/// # Arguments
/// - `text` (`&str`): Fehlermeldung oder Antwort-Body.
///
/// # Returns
/// `true` bei einem Treffer.
#[must_use]
pub(crate) fn is_context_length_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    CONTEXT_LENGTH_MESSAGE_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Fehlercodes, die zu viele oder zu große Bilder melden.
const IMAGE_LIMIT_ERROR_CODES: &[&str] =
    &["image_too_large", "image_file_too_large", "too_many_images"];

/// `true`, wenn `code` zu viele oder zu große Bilder meldet.
pub(crate) fn is_image_limit_code(code: &str) -> bool {
    IMAGE_LIMIT_ERROR_CODES
        .iter()
        .any(|known| code.eq_ignore_ascii_case(known))
}

/// `true`, wenn `text` eindeutig zu viele oder zu große Bilder meldet
/// (ASCII-case-insensitiv).
///
/// Abgedeckt: `too many images` (OpenAI-kompatible Gateways, Anthropic `Too
/// many images and documents`), Anthropic `image exceeds 5 MB maximum` und
/// `image dimensions exceed max allowed size`, vLLM `At most 1 image(s) may be
/// provided`. „Bilder nicht unterstützt“ ist kein Limit.
fn is_image_limit_message(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("too many images")
        || (lower.contains("image exceeds") && lower.contains("maximum"))
        || lower.contains("image dimensions exceed")
        || lower.split("at most ").skip(1).any(|rest| {
            let unit = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            unit.len() < rest.len() && unit.trim_start().starts_with("image")
        })
}

/// `true`, wenn der Provider den Request wegen zu vieler oder zu großer Bilder
/// abgelehnt hat.
///
/// Geprüft werden nur der Fehlercode und die strukturierte Meldung, nie der
/// Roh-Body: der kann einen Prompt wiedergeben, und ein falscher Treffer ließe
/// zu Unrecht Bilder weg.
pub(crate) fn is_image_limit_refusal(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 413 | 422) {
        return false;
    }
    provider_error_code(body).is_some_and(|code| is_image_limit_code(&code))
        || matches!(
            HttpProviderError::remote_response(status, None, body),
            HttpProviderError::RemoteResponse { message: Some(message), .. }
                if is_image_limit_message(&message)
        )
}

/// Obergrenze für einen aus `Retry-After` gelesenen Wert, bevor er in
/// Sekunden gespeichert wird (verhindert Überläufe bei absurden Headern).
const MAX_RETRY_AFTER_HINT_SECS: u64 = 24 * 60 * 60;

/// Liest `error.code` bzw. `error.type` aus einem JSON-Fehler-Body.
fn provider_error_code(body: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(body).ok()?;
    ["/error/code", "/error/type", "/code", "/type"]
        .iter()
        .find_map(|pointer| value.pointer(pointer).and_then(serde_json::Value::as_str))
        .map(str::to_ascii_lowercase)
}

/// Ermittelt eine vom Provider empfohlene Wartezeit in Sekunden.
///
/// # Description
/// Reihenfolge: `retry-after-ms` (Millisekunden, aufgerundet), `Retry-After`
/// als ganze Sekunden, danach der Body-Hinweis „wait N seconds“
/// (ASCII-case-insensitiv). HTTP-Datumsangaben in `Retry-After` werden
/// ignoriert. Ohne Hinweis `None` — **kein** erfundener Default, damit
/// [`crate::retry::RetryingProvider`] dann sein eigenes Backoff wählt.
///
/// # Arguments
/// - `retry_after` (`Option<&str>`): Wert des `Retry-After`-Headers.
/// - `retry_after_ms` (`Option<&str>`): Wert des `retry-after-ms`-Headers.
/// - `body` (`&str`): Antwort-Body (nur gelesen, nie zurückgegeben).
///
/// # Returns
/// Wartezeit in Sekunden, gedeckelt auf 24 h, oder `None`.
#[must_use]
pub(crate) fn retry_after_hint(
    retry_after: Option<&str>,
    retry_after_ms: Option<&str>,
    body: &str,
) -> Option<u64> {
    if let Some(millis) = retry_after_ms.and_then(|value| value.trim().parse::<u64>().ok()) {
        return Some(millis.div_ceil(1000).min(MAX_RETRY_AFTER_HINT_SECS));
    }
    if let Some(secs) = retry_after.and_then(|value| value.trim().parse::<u64>().ok()) {
        return Some(secs.min(MAX_RETRY_AFTER_HINT_SECS));
    }
    let lower = body.to_ascii_lowercase();
    let position = lower.find("wait ")?;
    let digits: String = lower[position + "wait ".len()..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits
        .parse::<u64>()
        .ok()
        .filter(|secs| *secs > 0)
        .map(|secs| secs.min(MAX_RETRY_AFTER_HINT_SECS))
}

/// Übersetzt eine nicht-erfolgreiche HTTP-Antwort in den `ModelError`-Vertrag.
///
/// # Description
/// | Status | Bedingung | Variante |
/// |---|---|---|
/// | 429 | `error.code/type` ∈ Kontingent-Codes | `QuotaExceeded` |
/// | 429 | sonst | `Transient{status:429, retry_after_secs}` |
/// | 401, 403 | — | `Auth` |
/// | 400, 413, 422 | Bild-Limit-Code oder eindeutige Bild-Limit-Meldung ([`is_image_limit_refusal`]) | `ImageLimit` |
/// | 400, 413, 422 | Kontextlängen-Code oder bekannte Kontextlängen-Meldung ([`is_context_length_message`]) | `ContextLength` |
/// | 408, 500–599 (inkl. 529) | — | `Transient{status, retry_after_secs}` |
/// | sonst | — | `RequestFailed` |
///
/// Die Meldung ist stets die bereinigte Diagnose aus
/// [`HttpProviderError::remote_response`] (nur strukturierte, begrenzte
/// Felder, kein Roh-Body).
///
/// # Arguments
/// - `status` (`u16`): HTTP-Status.
/// - `request_id` (`Option<&str>`): begrenzte Gateway-Request-ID.
/// - `retry_after_secs` (`Option<u64>`): siehe [`retry_after_hint`].
/// - `body` (`&str`): unvertrauenswürdiger Antwort-Body.
///
/// # Returns
/// Die passende [`ModelError`]-Variante.
#[must_use]
pub(crate) fn model_error_for_status(
    status: u16,
    request_id: Option<&str>,
    retry_after_secs: Option<u64>,
    body: &str,
) -> ModelError {
    let message =
        HttpProviderError::remote_response(status, request_id.map(str::to_owned), body).to_string();
    let code = provider_error_code(body);
    let code_in = |codes: &[&str]| code.as_deref().is_some_and(|code| codes.contains(&code));
    match status {
        429 if code_in(QUOTA_ERROR_CODES) => ModelError::QuotaExceeded { message },
        429 => ModelError::Transient {
            status: Some(status),
            retry_after_secs,
            message,
        },
        401 | 403 => ModelError::Auth { message },
        _ if is_image_limit_refusal(status, body) => ModelError::ImageLimit { message },
        400 | 413 | 422
            if code_in(CONTEXT_LENGTH_ERROR_CODES)
                || is_context_length_message(&message)
                || is_context_length_message(body) =>
        {
            ModelError::ContextLength { message }
        }
        408 | 500..=599 => ModelError::Transient {
            status: Some(status),
            retry_after_secs,
            message,
        },
        _ => ModelError::RequestFailed(message),
    }
}

/// Übersetzt einen `reqwest`-Transportfehler in den `ModelError`-Vertrag.
///
/// # Description
/// - Redirect-Ablehnung (W1-06b-Policy) → `RequestFailed` (nie retryable:
///   eine Wiederholung würde dieselbe Cross-Origin-Weiterleitung treffen).
/// - Zeitüberschreitung → `Timeout`.
/// - Verbindungsaufbau gescheitert oder Senden des Requests gescheitert
///   (`is_request`, z. B. geschlossene Keep-Alive-Verbindung) →
///   `Transient{status: None}`.
/// - Abbruch beim Lesen des Bodys (`body_phase = true`) → `Truncated`.
/// - sonst → `RequestFailed`.
///
/// # Arguments
/// - `error` (`reqwest::Error`): Transportfehler (übernommen).
/// - `body_phase` (`bool`): `true`, wenn der Fehler beim Lesen des Bodys auftrat.
///
/// # Returns
/// Die passende [`ModelError`]-Variante; die Meldung nennt keine Credentials
/// (reqwest rendert keine Header).
#[must_use]
pub(crate) fn model_error_for_transport(error: reqwest::Error, body_phase: bool) -> ModelError {
    let is_redirect = error.is_redirect();
    let is_timeout = error.is_timeout();
    // `is_request` ist reqwests Sammelart für „error sending request“ jenseits
    // der Verbindungsphase — typisch eine vom Server/Worker geschlossene
    // Keep-Alive-Verbindung nach einer längeren Pause (z. B. Freigabe-Warten).
    // Solche Fehler sind vorübergehend und dürfen vom `RetryingProvider`
    // wiederholt werden; im Body-Lesen bleibt es bei `Truncated`.
    let is_connect = error.is_connect() || (!body_phase && error.is_request());
    let message = HttpProviderError::from(error).to_string();
    if is_redirect {
        ModelError::RequestFailed(message)
    } else if is_timeout {
        ModelError::Timeout { message }
    } else if is_connect {
        ModelError::Transient {
            status: None,
            retry_after_secs: None,
            message,
        }
    } else if body_phase {
        ModelError::Truncated { message }
    } else {
        ModelError::RequestFailed(message)
    }
}

impl fmt::Debug for HttpProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for HttpProviderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) | Self::ClientBuild(error) => Some(error),
            _ => None,
        }
    }
}

impl From<reqwest::Error> for HttpProviderError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        HttpProviderError, is_context_length_message, is_image_limit_message,
        model_error_for_status, retry_after_hint,
    };
    use harw_core::ModelError;

    #[test]
    fn test_model_error_for_status_classification_table() {
        let quota = r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota","code":"insufficient_quota"}}"#;
        let rate = r#"{"error":{"message":"Rate limit reached","type":"requests","code":"rate_limit_exceeded"}}"#;
        let context = r#"{"error":{"message":"too long","code":"context_length_exceeded"}}"#;

        assert!(matches!(
            model_error_for_status(429, None, Some(7), rate),
            ModelError::Transient {
                status: Some(429),
                retry_after_secs: Some(7),
                ..
            }
        ));
        assert!(matches!(
            model_error_for_status(429, None, Some(7), quota),
            ModelError::QuotaExceeded { .. }
        ));
        assert!(matches!(
            model_error_for_status(401, None, None, "{}"),
            ModelError::Auth { .. }
        ));
        assert!(matches!(
            model_error_for_status(403, None, None, "{}"),
            ModelError::Auth { .. }
        ));
        assert!(matches!(
            model_error_for_status(400, None, None, context),
            ModelError::ContextLength { .. }
        ));
        assert!(matches!(
            model_error_for_status(400, None, None, rate),
            ModelError::RequestFailed(_)
        ));
        for status in [408_u16, 500, 502, 503, 529] {
            assert!(
                matches!(
                    model_error_for_status(status, None, None, "{}"),
                    ModelError::Transient { status: Some(got), .. } if got == status
                ),
                "status {status} must be transient"
            );
        }
        assert!(matches!(
            model_error_for_status(404, None, None, "{}"),
            ModelError::RequestFailed(_)
        ));
    }

    #[test]
    fn test_model_error_for_status_detects_provider_context_length_messages() {
        let bodies = [
            // Anthropic
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 215000 tokens > 200000 maximum"}}"#,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"input length and `max_tokens` exceed context limit: 190000 + 32000 > 200000"}}"#,
            // OpenAI
            r#"{"error":{"message":"This model's maximum context length is 128000 tokens. However, your messages resulted in 130000 tokens.","type":"invalid_request_error","code":null}}"#,
            // vLLM (Top-Level-`message`)
            r#"{"object":"error","message":"This model's maximum context length is 32768 tokens. However, you requested 40000 tokens.","type":"BadRequestError","code":400}"#,
            // Gateways
            r#"{"error":{"message":"Requested input exceeds the maximum number of tokens"}}"#,
            r#"{"error":{"message":"Too many tokens in request"}}"#,
            r#"{"message":"request would exceed context limit"}"#,
            r#"{"error":{"message":"bad request","type":"context_length_exceeded"}}"#,
            // Nicht-JSON-Body
            "upstream: prompt is too long",
        ];
        for body in bodies {
            for status in [400_u16, 413, 422] {
                assert!(
                    matches!(
                        model_error_for_status(status, None, None, body),
                        ModelError::ContextLength { .. }
                    ),
                    "status {status} body {body} must be ContextLength"
                );
            }
        }
    }

    #[test]
    fn test_model_error_for_status_context_patterns_do_not_misclassify() {
        let unrelated = r#"{"error":{"message":"invalid tool schema"}}"#;
        assert!(matches!(
            model_error_for_status(400, None, None, unrelated),
            ModelError::RequestFailed(_)
        ));
        // Ein 429 mit Token-Meldung bleibt ein Rate-Limit.
        let tpm = r#"{"error":{"message":"too many tokens per minute"}}"#;
        assert!(matches!(
            model_error_for_status(429, None, None, tpm),
            ModelError::Transient { .. }
        ));
        // 5xx bleibt transient, auch wenn die Meldung passt.
        assert!(matches!(
            model_error_for_status(503, None, None, "prompt is too long"),
            ModelError::Transient { .. }
        ));
    }

    #[test]
    fn test_model_error_for_status_detects_picture_limits() {
        let bodies = [
            (
                r#"{"error":{"message":"Too many images in request","type":"invalid_request_error"}}"#,
                "Too many images in request",
            ),
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Too many images and documents: 101 + 0 > 100"}}"#,
                "101 + 0 > 100",
            ),
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages.0.content.0.image.source.base64: image exceeds 5 MB maximum: 6000000 bytes > 5242880 bytes"}}"#,
                "5 MB maximum",
            ),
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"At least one of the image dimensions exceed max allowed size: 8000 pixels"}}"#,
                "8000 pixels",
            ),
            (
                r#"{"object":"error","message":"At most 1 image(s) may be provided in one request.","type":"BadRequestError","code":400}"#,
                "At most 1 image(s)",
            ),
            (
                r#"{"error":{"message":"bad input","code":"image_too_large"}}"#,
                "bad input",
            ),
            (r#"{"error":{"code":"too_many_images"}}"#, "too_many_images"),
        ];
        for (body, shown) in bodies {
            for status in [400_u16, 413, 422] {
                let error = model_error_for_status(status, None, None, body);
                assert!(
                    matches!(&error, ModelError::ImageLimit { message } if message.contains(shown)),
                    "status {status} body {body}: {error}"
                );
                assert!(!error.is_retryable());
            }
        }
    }

    #[test]
    fn test_model_error_for_status_keeps_other_refusals_apart_from_picture_limits() {
        let too_many = r#"{"error":{"message":"too many images per minute"}}"#;
        for status in [429_u16, 503] {
            assert!(matches!(
                model_error_for_status(status, None, None, too_many),
                ModelError::Transient { .. }
            ));
        }
        for (status, body) in [
            (400_u16, r#"{"error":{"message":"invalid image format"}}"#),
            (
                400,
                r#"{"error":{"message":"model does not support images"}}"#,
            ),
            (413, "{}"),
            (
                413,
                r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
            ),
            // Ein Roh-Body kann einen Prompt wiedergeben.
            (400, "echo: too many images"),
            (
                400,
                r#"{"error":{"message":"bad request"},"input":"too many images"}"#,
            ),
            (404, too_many),
        ] {
            assert!(
                matches!(
                    model_error_for_status(status, None, None, body),
                    ModelError::RequestFailed(_)
                ),
                "status {status} body {body}"
            );
        }
        assert!(matches!(
            model_error_for_status(
                400,
                None,
                None,
                r#"{"error":{"message":"prompt is too long: 215000 tokens > 200000 maximum"}}"#
            ),
            ModelError::ContextLength { .. }
        ));
    }

    #[test]
    fn test_is_image_limit_message_checks_every_at_most() {
        assert!(is_image_limit_message("AT MOST 4 IMAGES"));
        assert!(is_image_limit_message(
            "at most 2 tools and at most 10images are allowed"
        ));
        assert!(!is_image_limit_message("at most images"));
        assert!(!is_image_limit_message("at most 4 tools per image"));
        assert!(!is_image_limit_message(""));
    }

    #[test]
    fn test_is_context_length_message_is_case_insensitive() {
        assert!(is_context_length_message("PROMPT IS TOO LONG"));
        assert!(is_context_length_message("Maximum Context Length exceeded"));
        assert!(!is_context_length_message("rate limit reached"));
        assert!(!is_context_length_message(""));
    }

    #[test]
    fn test_model_error_for_status_context_length_does_not_echo_raw_body() {
        let error = model_error_for_status(400, None, None, "prompt is too long secret-token");
        assert!(matches!(error, ModelError::ContextLength { .. }));
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn test_model_error_for_status_retryability_matches_contract() {
        let quota = r#"{"error":{"code":"insufficient_quota"}}"#;
        assert!(model_error_for_status(429, None, None, "{}").is_retryable());
        assert!(model_error_for_status(529, None, None, "{}").is_retryable());
        assert!(!model_error_for_status(429, None, None, quota).is_retryable());
        assert!(!model_error_for_status(400, None, None, "{}").is_retryable());
        assert!(!model_error_for_status(401, None, None, "{}").is_retryable());
    }

    #[test]
    fn test_model_error_for_status_does_not_echo_raw_body() {
        let error = model_error_for_status(503, None, None, "upstream secret-token raw");
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn test_retry_after_hint_sources_and_order() {
        assert_eq!(retry_after_hint(Some("12"), None, ""), Some(12));
        assert_eq!(retry_after_hint(Some("12"), Some("1500"), ""), Some(2));
        assert_eq!(
            retry_after_hint(None, None, "Please wait 9 seconds."),
            Some(9)
        );
        assert_eq!(
            retry_after_hint(Some("Tue, 16 Jul 2026 12:00:00 GMT"), None, "no hint"),
            None
        );
        assert_eq!(retry_after_hint(None, None, ""), None);
        assert_eq!(
            retry_after_hint(Some("99999999"), None, ""),
            Some(24 * 60 * 60)
        );
    }

    #[test]
    fn test_timer_unavailable_display_names_reason() {
        let error = HttpProviderError::TimerUnavailable {
            reason: "thread spawn failed".to_owned(),
        };
        assert_eq!(
            error.to_string(),
            "retry backoff timer unavailable: thread spawn failed"
        );
    }

    #[test]
    fn unsupported_credential_reference_does_not_disclose_reference() {
        let error = HttpProviderError::UnsupportedCredentialReference {
            reference: "secrets:service/api-key-with-secret-material".to_owned(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("unsupported credential reference"));
        assert!(!rendered.contains("service/api-key-with-secret-material"));
    }

    #[test]
    fn remote_response_discards_unstructured_body() {
        let error = HttpProviderError::remote_response(
            502,
            Some("gateway-request-7".to_owned()),
            "upstream token=super-secret and raw HTML",
        );
        let rendered = error.to_string();
        assert!(rendered.contains("HTTP 502"));
        assert!(rendered.contains("gateway-request-7"));
        assert!(!rendered.contains("super-secret"));
        assert!(!rendered.contains("raw HTML"));
    }

    #[test]
    fn remote_response_keeps_only_bounded_structured_message() {
        let error = HttpProviderError::remote_response(
            429,
            None,
            r#"{"error":{"message":"  retry\n shortly  "},"body":"secret"}"#,
        );
        assert_eq!(
            error.to_string(),
            "provider returned HTTP 429: retry shortly"
        );
    }

    /// Export 429: Anthropic meldete nur `"message": "Error"`; der Typ
    /// `rate_limit_error` muss in der Meldung stehen.
    #[test]
    fn remote_response_prefixes_error_type() {
        let error = HttpProviderError::remote_response(
            429,
            Some("req_011".to_owned()),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"Error"}}"#,
        );
        assert_eq!(
            error.to_string(),
            "provider returned HTTP 429 (request_id: req_011): rate_limit_error: Error"
        );
        let typed_only = HttpProviderError::remote_response(
            529,
            None,
            r#"{"type":"error","error":{"type":"overloaded_error"}}"#,
        );
        assert_eq!(
            typed_only.to_string(),
            "provider returned HTTP 529: overloaded_error"
        );
    }

    #[test]
    fn legacy_api_error_also_does_not_disclose_body() {
        let error = HttpProviderError::Api {
            status: 500,
            body: "response-secret".to_owned(),
        };
        assert_eq!(error.to_string(), "provider returned HTTP 500");
    }

    #[test]
    fn empty_provider_set_has_typed_router_error() {
        assert_eq!(
            HttpProviderError::EmptyProviderSet.to_string(),
            "cannot construct provider router: provider set is empty"
        );
    }

    #[test]
    fn missing_configured_default_provider_has_typed_router_error() {
        let error = HttpProviderError::DefaultProviderNotFound {
            name: "missing-provider".to_owned(),
        };
        assert_eq!(
            error.to_string(),
            "cannot construct provider router: configured default provider not found: missing-provider"
        );
    }
}
