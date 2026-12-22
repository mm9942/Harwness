//! Fehlertyp der fanotify-Sonde `harw-probe-fs`.
//!
//! # Verantwortungsbereich
//! [`ProbeError`] erfasst Fehler im Metadatenmodus der Linux-Test-VM,
//! bei der Landlock-Durchsetzung ([`crate::landlock`]), der
//! fanotify-Quelle ([`crate::source`]), beim Senden zum Sentinel
//! ([`crate::sink`]), in der Sammelschleife ([`crate::collect`]), bei der
//! DoD-Konfiguration, im Beobachtungsbereich ([`crate::watch`], PL-100 WP1.6)
//! und beim `completions`-Unterbefehl. Kommandozeilen-
//! fehler gehören **nicht** hierher — `clap::Error` behandelt `main`
//! direkt, ohne Umweg über diesen Typ (Muster: `harw-sentinel/src/main.rs`).
//!
//! # Warum kein `harw-macros`
//! Die für diesen Knoten ursprünglich festgelegte Abhängigkeitsliste enthält
//! `harw-macros` nicht, und dieser Knoten führt keine zusätzliche
//! Abhängigkeit ein, die nicht durch die während dieses Knotens
//! nachgewiesene Notwendigkeit gedeckt ist (siehe `crate`-Moduldoku,
//! Abschnitt „Was sich gegenüber dem ursprünglichen Auftrag geändert hat").
//! `Display`, `Debug` (delegiert an `Display`) und `std::error::Error` sind
//! deshalb von Hand geschrieben statt über
//! `#[derive(harw_macros::HarwError)]` erzeugt — inhaltlich dieselbe Form
//! wie `harw_dod_cap::SensorError` und `harw-sentinel::ipc::IpcError`, nur
//! ohne das Makro. Kein `anyhow`, kein `thiserror`.
//!
//! # Inhaltsfreiheit
//! [`ProbeError::Sensor`] ist inhaltsfrei (delegiert an
//! `harw_dod_cap::SensorError`, das es selbst ist). Die übrigen Varianten
//! tragen genau so viel Kontext wie `harw-sentinel::ipc::IpcError::Bind`
//! (den vom Betreiber selbst konfigurierten Socket-Pfad) — kein
//! Dateiinhalt, kein vom Host gelesenes Geheimnis.
//! [`ProbeError::Completions`] trägt höchstens Pfade der Shell-
//! Konfiguration des aufrufenden Nutzers (Completion-Datei, rc-Datei).
//!
//! # Exportierte Typen
//! [`ProbeError`].
//!
//! # Nebenläufigkeit
//! Reine Daten ohne innere Veränderlichkeit: `Send + Sync`.
//!
//! # Examples
//! ```rust,ignore
//! use crate::error::ProbeError;
//!
//! let err = ProbeError::LandlockUnavailable;
//! assert!(err.to_string().contains("Landlock"));
//! ```

use std::fmt;

/// Fehler dieser Sonde.
///
/// # Description
/// Siehe Moduldoku für die Einteilung der Varianten und die
/// Inhaltsfreiheits-Ausnahme.
#[cfg_attr(test, allow(dead_code, reason = "wire fixture error coverage"))]
pub enum ProbeError {
    /// Landlock hat den konfigurierten Lesebereich nicht vollständig
    /// durchgesetzt (jeder Ausgang außer `RulesetStatus::FullyEnforced`).
    ///
    /// Für dieses Binary immer ein harter Startfehler — siehe
    /// [`crate::landlock`]-Moduldoku, Abschnitt „Die harte Entscheidung".
    #[cfg(test)]
    LandlockUnavailable,
    /// Die reale fanotify-Ereignisquelle ist nicht verfügbar (siehe
    /// [`crate::source`]).
    FanotifySourceUnavailable,
    /// Metadatenmodus nicht verfügbar. Keine Pfade oder Systemfehler ausgeben.
    MetadataUnavailable,
    /// Der Verbindungsaufbau zum Sentinel-Socket ist gescheitert.
    ///
    /// # Arguments
    /// - `path`: der konfigurierte Socket-Pfad, so wie der Betreiber ihn
    ///   über `--sentinel-socket` angegeben hat (kein Hostgeheimnis).
    #[cfg(test)]
    SentinelConnectFailed {
        /// Der Pfad, unter dem der Verbindungsaufbau fehlschlug.
        path: String,
    },
    /// Das Senden eines Ereignisses an den Sentinel ist gescheitert.
    #[cfg(test)]
    SentinelSendFailed,
    /// Ein geformtes Ereignis ließ sich nicht als JSON kodieren.
    ///
    /// # Arguments
    /// - `source` (`serde_json::Error`): die zugrunde liegende Serde-Ursache.
    ///   Über `std::error::Error::source()` verlinkt.
    #[cfg(test)]
    EventEncodeFailed(serde_json::Error),
    /// Ein Sensorfehler aus der Sammelschleife.
    ///
    /// # Arguments
    /// - `source` (`harw_dod_cap::SensorError`): der zugrunde liegende,
    ///   inhaltsfreie Sensorfehler. Über `std::error::Error::source()`
    ///   verlinkt.
    #[cfg(test)]
    Sensor(harw_dod_cap::SensorError),
    /// Der `completions`-Unterbefehl ist gescheitert (Skriptausgabe,
    /// Installation oder Deinstallation).
    ///
    /// # Arguments
    /// - `source` (`harw_completions::CompletionError`): die zugrunde
    ///   liegende Ursache. Über `std::error::Error::source()` verlinkt.
    Completions(harw_completions::CompletionError),
    /// Die DoD-Konfiguration ist nicht lesbar, nicht vertrauenswürdig oder
    /// ungültig (PL-100 WP1.6, fail closed; siehe [`crate::watch`]).
    ///
    /// # Arguments
    /// - `source` (`harw_dod_config::ConfigError`): die Ursache; nennt
    ///   höchstens den administrativ konfigurierten Pfad und escapt einen
    ///   abgelehnten Eintrag. Über `std::error::Error::source()` verlinkt.
    #[cfg(test)]
    Config(harw_dod_config::ConfigError),
    /// Nach Flag, Konfiguration und Vorgabe bleibt keine einzige Wurzel —
    /// die Sonde wäre still blind (PL-100 WP1.6).
    #[cfg(test)]
    EmptyWatchScope,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(test)]
            Self::LandlockUnavailable => write!(
                f,
                "Landlock did not fully enforce the configured read scope; refusing to start"
            ),
            Self::FanotifySourceUnavailable => write!(
                f,
                "fanotify event source is unavailable pending descriptor-free collection and Linux VM verification"
            ),
            Self::MetadataUnavailable => f.write_str("filesystem metadata collection unavailable"),
            #[cfg(test)]
            Self::SentinelConnectFailed { path } => {
                write!(f, "failed to connect to sentinel socket at '{path}'")
            }
            #[cfg(test)]
            Self::SentinelSendFailed => write!(f, "failed to send an event to the sentinel"),
            #[cfg(test)]
            Self::EventEncodeFailed(source) => {
                write!(f, "failed to encode a security event as JSON: {source}")
            }
            #[cfg(test)]
            Self::Sensor(source) => write!(f, "sensor error: {source}"),
            Self::Completions(source) => write!(f, "shell completions failed: {source}"),
            #[cfg(test)]
            Self::Config(source) => write!(f, "DoD configuration unusable: {source}"),
            #[cfg(test)]
            Self::EmptyWatchScope => write!(
                f,
                "no scope root and no home root to watch; refusing to start blind"
            ),
        }
    }
}

impl fmt::Debug for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for ProbeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            #[cfg(test)]
            Self::EventEncodeFailed(source) => Some(source),
            #[cfg(test)]
            Self::Sensor(source) => Some(source),
            Self::Completions(source) => Some(source),
            #[cfg(test)]
            Self::Config(source) => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
impl From<harw_dod_cap::SensorError> for ProbeError {
    fn from(err: harw_dod_cap::SensorError) -> Self {
        Self::Sensor(err)
    }
}

#[cfg(test)]
impl From<serde_json::Error> for ProbeError {
    fn from(err: serde_json::Error) -> Self {
        Self::EventEncodeFailed(err)
    }
}

impl From<harw_completions::CompletionError> for ProbeError {
    fn from(err: harw_completions::CompletionError) -> Self {
        Self::Completions(err)
    }
}

#[cfg(test)]
impl From<harw_dod_config::ConfigError> for ProbeError {
    fn from(err: harw_dod_config::ConfigError) -> Self {
        Self::Config(err)
    }
}

#[cfg(test)]
mod tests {
    use super::ProbeError;
    use crate::test_support::{TestError, TestResult};

    #[test]
    fn test_empty_watch_scope_display_is_exact() {
        assert_eq!(
            ProbeError::EmptyWatchScope.to_string(),
            "no scope root and no home root to watch; refusing to start blind"
        );
    }

    #[test]
    fn test_config_error_is_wrapped_and_linked() {
        let err: ProbeError = harw_dod_config::ConfigError::MissingActiveProfile.into();
        assert!(matches!(err, ProbeError::Config(_)));
        assert!(err.to_string().starts_with("DoD configuration unusable: "));
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_landlock_unavailable_display_is_exact() {
        assert_eq!(
            ProbeError::LandlockUnavailable.to_string(),
            "Landlock did not fully enforce the configured read scope; refusing to start"
        );
    }

    #[test]
    fn test_fanotify_source_unavailable_display_is_exact() {
        assert_eq!(
            ProbeError::FanotifySourceUnavailable.to_string(),
            "fanotify event source is unavailable pending descriptor-free collection and Linux VM verification"
        );
    }

    #[test]
    fn test_metadata_unavailable_is_content_free() {
        let err = ProbeError::MetadataUnavailable;
        assert_eq!(
            err.to_string(),
            "filesystem metadata collection unavailable"
        );
        assert_eq!(format!("{err:?}"), err.to_string());
        assert!(std::error::Error::source(&err).is_none());
    }

    #[test]
    fn test_sentinel_connect_failed_display_includes_the_configured_path() {
        let err = ProbeError::SentinelConnectFailed {
            path: "/run/harw-sentinel.sock".to_owned(),
        };
        assert_eq!(
            err.to_string(),
            "failed to connect to sentinel socket at '/run/harw-sentinel.sock'"
        );
    }

    #[test]
    fn test_sentinel_send_failed_display_is_exact() {
        assert_eq!(
            ProbeError::SentinelSendFailed.to_string(),
            "failed to send an event to the sentinel"
        );
    }

    #[test]
    fn test_debug_delegates_to_display() {
        let err = ProbeError::LandlockUnavailable;
        assert_eq!(format!("{err:?}"), err.to_string());
    }

    #[test]
    fn test_sensor_error_source_links_to_underlying_sensor_error() {
        let err = ProbeError::Sensor(harw_dod_cap::SensorError::OutsideScope);
        assert!(std::error::Error::source(&err).is_some());
    }

    #[test]
    fn test_from_sensor_error_wraps_into_sensor_variant() {
        let mapped: ProbeError = harw_dod_cap::SensorError::MalformedSource.into();
        assert!(matches!(
            mapped,
            ProbeError::Sensor(harw_dod_cap::SensorError::MalformedSource)
        ));
    }

    #[test]
    fn test_from_serde_json_error_wraps_into_event_encode_failed() -> TestResult {
        let result = serde_json::from_str::<serde_json::Value>("{not valid json");
        let Err(json_err) = result else {
            return Err(TestError::Unexpected(
                "deliberately malformed JSON: Err erwartet".to_owned(),
            ));
        };
        let mapped: ProbeError = json_err.into();
        assert!(matches!(mapped, ProbeError::EventEncodeFailed(_)));
        assert!(std::error::Error::source(&mapped).is_some());
        Ok(())
    }
}
