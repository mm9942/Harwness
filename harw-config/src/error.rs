use std::ops::Range;
use std::path::Path;

use harw_macros::HarwError;

#[derive(Debug, HarwError)]
pub enum ConfigError {
    #[msg("config file not found: {0}")]
    FileNotFound(String),

    #[msg("failed to parse TOML: {0}")]
    TomlParse(String),

    #[msg("failed to read file '{path}': {reason}")]
    ReadFailed { path: String, reason: String },

    #[msg("agent '{name}' not found in any layer")]
    AgentNotFound { name: String },

    #[msg("provider '{name}' not found")]
    ProviderNotFound { name: String },

    #[msg("invalid config: {0}")]
    Invalid(String),

    // Trägt bewusst nur einen festen Grund, nie den abgelehnten Wert: der kann
    // ein versehentlich eingetragenes Klartext-Secret sein.
    #[msg(
        "invalid secret reference: {0}; expected env:NAME, file:PATH, file-json:PATH#/POINTER, keyring:ENTRY or secrets:ID"
    )]
    InvalidSecretRef(&'static str),

    #[msg("duplicate {kind} name '{name}' within a single config layer")]
    DuplicateName { kind: String, name: String },

    #[msg("unresolved {kind} reference '{reference}'")]
    UnresolvedRef { kind: String, reference: String },

    #[msg(
        "plaintext secret found in '{file}' field '{field}' — use env:/file:/keyring:/secrets: instead"
    )]
    PlaintextSecret { file: String, field: String },

    #[msg("channel token '{reference}' is reused by more than one channel binding")]
    DuplicateChannelToken { reference: String },

    #[msg(
        "internal error: key '{key}' was just normalised to {expected} but could not be read back as one"
    )]
    WriterShapeMismatch { key: String, expected: &'static str },

    #[msg(
        "configuration was committed, but directory sync failed and crash durability is uncertain: {0}"
    )]
    CommittedDurabilityUncertain(std::io::Error),

    #[from]
    Io(std::io::Error),
}

impl ConfigError {
    /// Baut einen [`ConfigError::TomlParse`], der Datei und Zeile nennt, aber
    /// keinen Dateiinhalt.
    ///
    /// Das `Display` von `toml::de::Error` und `toml_edit::TomlError` zitiert
    /// die Quellzeile, in der ein Klartext-Secret stehen kann. Aufrufer geben
    /// deshalb nur `error.span()` und `error.message()` weiter; Pfad und
    /// Zeilennummer ersetzen das Zitat. Auch einen Wert, den Serde bei einem
    /// Typfehler in `message` nennt, übernimmt die Meldung nicht.
    pub fn toml_parse(
        path: &Path,
        content: &str,
        span: Option<Range<usize>>,
        message: &str,
    ) -> Self {
        Self::TomlParse(format!(
            "{}: {}",
            path.display(),
            Self::toml_reason(content, span, message)
        ))
    }

    /// Der Teil von [`Self::toml_parse`] ohne Pfad, für Fehlertypen, die ihn
    /// schon selbst nennen: Zeile und Grund, nie Dateiinhalt.
    #[must_use]
    pub fn toml_reason(content: &str, span: Option<Range<usize>>, message: &str) -> String {
        let message = without_refused_value(message.trim_end());
        // `.get`: eine Span außerhalb des Inhalts ergibt keine Zeile, kein Panic.
        let line = span
            .and_then(|span| content.as_bytes().get(..span.start))
            .map(|before| 1 + before.iter().filter(|byte| **byte == b'\n').count());
        match line {
            Some(line) => format!("line {line}: {message}"),
            None => message,
        }
    }
}

/// Entfernt den abgelehnten Wert aus den Serde-Meldungen, die ihn zitieren
/// (`invalid type: string "…", expected a map`); alle anderen bleiben gleich.
/// Zahlen zählen dazu: ein Secret nur aus Ziffern kann ohne Anführungszeichen
/// eingetragen sein.
fn without_refused_value(message: &str) -> String {
    for prefix in [
        "invalid type: string",
        "invalid value: string",
        "invalid type: integer",
        "invalid value: integer",
        "invalid type: floating point",
        "invalid value: floating point",
        "unknown variant",
    ] {
        if message.starts_with(prefix) {
            // Letztes Vorkommen: der Wert selbst darf den Trenner enthalten.
            return match message.rsplit_once(", expected ") {
                Some((_, expected)) => format!("{prefix}, expected {expected}"),
                None => prefix.to_owned(),
            };
        }
    }
    message.to_owned()
}
